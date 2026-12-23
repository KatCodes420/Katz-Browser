//! Main orchestration entry point for Katz Browser.

use std::cell::{Cell, Ref, RefCell, RefMut};
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::{Rc, Weak};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use katz_dom::{Document, DomError, ElementNamespace, NodeId, NodeKind};
use katz_html::ParserInput;
use katz_js::{
    CallContext, HostAccessorDescriptor, HostObject, ModuleGraph, ModuleResolver, ModuleSource,
};
use serde_json::Value as JsonValue;
use sha2::{Digest, Sha256, Sha384, Sha512};
use url::Url;

pub use katz_js::{JsError, Runtime as JsRuntime, Value as JsValue};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ParserResourceKind {
    Async,
    Defer,
    ModuleAsync,
    ModuleDefer,
}

#[derive(Debug)]
struct ParserResourceCompletionMessage {
    script_index: usize,
    kind: ParserResourceKind,
    requested_url: Option<String>,
    integrity: Option<String>,
    fetch_options: ScriptResourceFetchOptions,
    result: Result<ScriptResourceFetchResponse, ScriptResourceError>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct KatzEngine;

/// Supplies computed CSS values without coupling the DOM runtime to a CSS engine.
pub trait ComputedStyleResolver: std::fmt::Debug {
    fn resolve(
        &self,
        document: &Document,
        node_id: NodeId,
    ) -> Result<Vec<(String, String)>, JsError>;
}

#[derive(Debug)]
struct DomEnvironment {
    document: RefCell<Document>,
    nodes: RefCell<HashMap<NodeId, Weak<DomNode>>>,
    collections: RefCell<HashMap<(NodeId, CollectionQuery), Weak<DomCollection>>>,
    image_intrinsic_sizes: RefCell<HashMap<NodeId, (u32, u32)>>,
    canvas_contexts: RefCell<HashMap<NodeId, Rc<Canvas2DContext>>>,
    mutation_observers: RefCell<Vec<Weak<MutationObserverHost>>>,
    interface_prototypes: RefCell<DomInterfacePrototypes>,
    events: Weak<EventRegistry>,
    parser_input: RefCell<Option<ParserInput>>,
    attempted_scripts: RefCell<HashSet<NodeId>>,
    dynamic_script_report: RefCell<ScriptExecutionReport>,
    script_source_diagnostics: RefCell<Vec<ScriptSourceDiagnostic>>,
    deferred_scripts: RefCell<Vec<DeferredScript>>,
    resource_completion_sender: Sender<ParserResourceCompletionMessage>,
    resource_completion_receiver: RefCell<Receiver<ParserResourceCompletionMessage>>,
    scripting_enabled: bool,
    document_base_url: Option<String>,
    script_resource_loader: Option<Rc<dyn ScriptResourceLoader>>,
    computed_style_resolver: Option<Rc<dyn ComputedStyleResolver>>,
    import_map: RefCell<ImportMap>,
    resolved_module_set: Rc<RefCell<HashSet<SpecifierResolutionRecord>>>,
}

#[derive(Clone, Debug, Default)]
struct DomInterfacePrototypes {
    event_target: Option<JsValue>,
    window: Option<JsValue>,
    node: Option<JsValue>,
    document: Option<JsValue>,
    document_fragment: Option<JsValue>,
    document_type: Option<JsValue>,
    character_data: Option<JsValue>,
    text: Option<JsValue>,
    comment: Option<JsValue>,
    processing_instruction: Option<JsValue>,
    svg_element: Option<JsValue>,
    element: Option<JsValue>,
    html_element: Option<JsValue>,
    html_image_element: Option<JsValue>,
    image: Option<JsValue>,
    event: Option<JsValue>,
    mouse_event: Option<JsValue>,
}

const MAX_CANVAS_CONTEXTS: usize = 128;
const MAX_CANVAS_DIMENSION: u32 = 8192;
const MAX_CANVAS_TOTAL_PIXELS: usize = 16_777_216;

#[derive(Clone, Debug)]
struct CanvasDrawingState {
    fill_style: String,
    stroke_style: String,
    global_alpha: f64,
    line_width: f64,
}

#[derive(Debug)]
struct CanvasSurface {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
    fill_style: String,
    stroke_style: String,
    global_alpha: f64,
    line_width: f64,
    saved_states: Vec<CanvasDrawingState>,
}

impl CanvasSurface {
    fn new(width: u32, height: u32) -> Result<Self, JsError> {
        if width > MAX_CANVAS_DIMENSION || height > MAX_CANVAS_DIMENSION {
            return Err(JsError::LimitExceeded("canvas dimensions"));
        }

        let pixels = (width as usize)
            .checked_mul(height as usize)
            .ok_or(JsError::LimitExceeded("canvas pixel buffer"))?;

        if pixels > MAX_CANVAS_TOTAL_PIXELS {
            return Err(JsError::LimitExceeded("canvas pixel buffer"));
        }

        let bytes = pixels
            .checked_mul(4)
            .ok_or(JsError::LimitExceeded("canvas pixel buffer"))?;

        let mut rgba = Vec::new();
        rgba.try_reserve_exact(bytes)
            .map_err(|_| JsError::LimitExceeded("canvas pixel buffer"))?;
        rgba.resize(bytes, 0);

        Ok(Self {
            width,
            height,
            rgba,
            fill_style: "#000000".to_owned(),
            stroke_style: "#000000".to_owned(),
            global_alpha: 1.0,
            line_width: 1.0,
            saved_states: Vec::new(),
        })
    }

    fn drawing_state(&self) -> CanvasDrawingState {
        CanvasDrawingState {
            fill_style: self.fill_style.clone(),
            stroke_style: self.stroke_style.clone(),
            global_alpha: self.global_alpha,
            line_width: self.line_width,
        }
    }

    fn restore_drawing_state(&mut self, state: CanvasDrawingState) {
        self.fill_style = state.fill_style;
        self.stroke_style = state.stroke_style;
        self.global_alpha = state.global_alpha;
        self.line_width = state.line_width;
    }
}

#[derive(Debug)]
struct Canvas2DContext {
    environment: Weak<DomEnvironment>,
    node_id: NodeId,
    surface: Rc<RefCell<CanvasSurface>>,
    properties: RefCell<HashMap<String, JsValue>>,
}

#[derive(Debug)]
struct EventRegistry {
    listeners: RefCell<HashMap<NodeId, Vec<DomEventListener>>>,
    event_handlers: RefCell<HashMap<(NodeId, String), DomEventHandler>>,
    next_listener_id: Cell<u64>,
}

#[derive(Clone, Debug)]
struct DomEventHandler {
    id: u64,
    callback: JsValue,
}

#[derive(Clone, Debug)]
enum DomEventInvocation {
    Listener(u64),
    Handler(u64),
}

#[derive(Clone, Debug)]
struct DomEventListener {
    id: u64,
    event_type: String,
    callback: JsValue,
    capture: bool,
    once: bool,
}

/// Keyboard-specific data attached to a host-dispatched keyboard event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyboardEventData {
    pub key: String,
    pub code: String,
    pub repeat: bool,
    pub shift_key: bool,
    pub ctrl_key: bool,
    pub alt_key: bool,
    pub meta_key: bool,
}

#[derive(Clone, Debug)]
struct EventDispatchOptions {
    bubbles: bool,
    cancelable: bool,
    keyboard: Option<KeyboardEventData>,
    mouse: Option<MouseEventData>,
    require_connected: bool,
}

/// Mouse-specific data attached to a host-dispatched mouse event.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MouseEventData {
    pub client_x: f64,
    pub client_y: f64,
    /// Standard DOM button value; -1 means no changed button.
    pub button: i16,
    /// Standard DOM buttons bitmask.
    pub buttons: u16,
    pub shift_key: bool,
    pub ctrl_key: bool,
    pub alt_key: bool,
    pub meta_key: bool,
}

#[derive(Debug)]
struct DomEventState {
    event_type: String,
    bubbles: bool,
    cancelable: bool,
    default_prevented: bool,
    keyboard: Option<KeyboardEventData>,
    mouse: Option<MouseEventData>,
    detail: Option<JsValue>,
    initialized: bool,
    dispatching: bool,
    target: Option<NodeId>,
    current_target: Option<NodeId>,
    event_phase: u8,
    stop_propagation: bool,
    stop_immediate: bool,
}

#[derive(Clone, Debug)]
struct DomEvent {
    environment: Rc<DomEnvironment>,
    state: Rc<RefCell<DomEventState>>,
    prototype_override: RefCell<Option<Option<JsValue>>>,
    properties: RefCell<HashMap<String, JsValue>>,
    non_enumerable: RefCell<HashSet<String>>,
}

#[derive(Clone, Debug)]
struct DomExceptionHost {
    name: String,
    message: String,
    prototype: JsValue,
}

impl HostObject for DomExceptionHost {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn prototype(&self) -> Option<JsValue> {
        Some(self.prototype.clone())
    }

    fn get(&self, property: &str) -> Result<JsValue, JsError> {
        match property {
            "name" => Ok(JsValue::String(self.name.clone())),
            "message" => Ok(JsValue::String(self.message.clone())),
            "code" => {
                let code = match self.name.as_str() {
                    "IndexSizeError" => 1,
                    "DomStringSizeError" => 2,
                    "HierarchyRequestError" => 3,
                    "WrongDocumentError" => 4,
                    "InvalidCharacterError" => 5,
                    "NoDataAllowedError" => 6,
                    "NoModificationAllowedError" => 7,
                    "NotFoundError" => 8,
                    "NotSupportedError" => 9,
                    "InUseAttributeError" => 10,
                    "InvalidStateError" => 11,
                    "SyntaxError" => 12,
                    "InvalidModificationError" => 13,
                    "NamespaceError" => 14,
                    "InvalidAccessError" => 15,
                    "ValidationError" => 16,
                    "TypeMismatchError" => 17,
                    "SecurityError" => 18,
                    "NetworkError" => 19,
                    "AbortError" => 20,
                    "URLMismatchError" => 21,
                    "QuotaExceededError" => 22,
                    "TimeoutError" => 23,
                    "InvalidNodeTypeError" => 24,
                    "DataCloneError" => 25,
                    _ => 0,
                };
                Ok(JsValue::Number(code as f64))
            }
            "toString" => {
                let name = self.name.clone();
                let message = self.message.clone();
                Ok(JsValue::native_function("toString", move |_arguments| {
                    let name = if name.is_empty() { "Error" } else { &name };
                    let result = if message.is_empty() {
                        name.to_owned()
                    } else {
                        format!("{name}: {message}")
                    };
                    Ok(JsValue::String(result))
                }))
            }
            _ => Ok(JsValue::Undefined),
        }
    }

    fn set(&self, property: &str, _value: JsValue) -> Result<(), JsError> {
        match property {
            "name" | "message" | "code" => Err(JsError::Type(format!(
                "DOMException property '{property}' is read-only"
            ))),
            _ => Ok(()),
        }
    }
}

/// Result of executing the inline classic scripts found in a document.
#[derive(Debug, Default)]
pub struct ScriptExecutionReport {
    /// Number of HTML script elements discovered in document order.
    pub discovered: usize,
    /// Number of scripts evaluated successfully.
    pub executed: usize,
    /// Number of scripts skipped because execution was disabled or unsupported.
    pub skipped: usize,
    /// Errors from individual scripts. Later scripts are still attempted.
    pub errors: Vec<ScriptExecutionError>,
}

/// Result of processing due JavaScript timers on the runtime-owning thread.
#[derive(Debug, Default)]
pub struct TimerExecutionReport {
    /// Number of timer callbacks invoked.
    pub executed: usize,
    /// Callback errors; remaining due timers are still processed.
    pub errors: Vec<JsError>,
}

/// An error raised while evaluating one inline script.
#[derive(Debug)]
pub struct ScriptExecutionError {
    /// One-based position among discovered HTML script elements.
    pub script_index: usize,
    pub error: JsError,
}

/// Opt-in, bounded source context for a failed script evaluation.
#[derive(Debug)]
pub struct ScriptSourceDiagnostic {
    pub script_index: usize,
    pub source_length_bytes: usize,
    pub excerpt: String,
    pub truncated: bool,
}

const MAX_SCRIPT_SOURCE_DIAGNOSTICS: usize = 64;
const MAX_SCRIPT_SOURCE_DIAGNOSTIC_EXCERPT_CHARS: usize = 4_096;

fn record_script_source_diagnostic(
    diagnostics: &mut Vec<ScriptSourceDiagnostic>,
    script_index: usize,
    script_source: &str,
) {
    if diagnostics.len() >= MAX_SCRIPT_SOURCE_DIAGNOSTICS {
        return;
    }

    let mut characters = script_source.chars();
    let excerpt = characters
        .by_ref()
        .take(MAX_SCRIPT_SOURCE_DIAGNOSTIC_EXCERPT_CHARS)
        .collect();
    let truncated = characters.next().is_some();

    diagnostics.push(ScriptSourceDiagnostic {
        script_index,
        source_length_bytes: script_source.len(),
        excerpt,
        truncated,
    });
}

/// Maximum UTF-8 byte length accepted for one external script resource.
pub const MAX_SCRIPT_RESOURCE_BYTES: usize = 2 * 1024 * 1024;

/// A request for an external script resource.
///
/// `src` is the original, untrusted HTML attribute value. The trusted loader
/// resolves it against `base_url` and applies its own URL and network policy.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScriptResourceRequest {
    pub src: String,
    /// ASCII-serialized origin of the document initiating this request.
    /// Opaque document origins are represented by "null".
    pub origin: String,
    pub base_url: Option<String>,
    pub max_bytes: usize,
}

/// Fetch mode required for an external script resource.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ScriptResourceRequestMode {
    /// Fetch without CORS response sharing.
    NoCors,
    /// Fetch using the CORS protocol.
    Cors,
}

/// Credentials policy for an external script resource.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ScriptResourceCredentialsMode {
    /// Send credentials only for same-origin requests.
    SameOrigin,
    /// Include credentials for cross-origin requests too.
    Include,
}

/// Fetch options derived from the HTML script element and its type.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScriptResourceFetchOptions {
    pub mode: ScriptResourceRequestMode,
    pub credentials_mode: ScriptResourceCredentialsMode,
}

/// A successfully loaded external script resource.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScriptResourceResponse {
    /// Strictly UTF-8-decoded response body.
    ///
    /// Module loaders must reject invalid UTF-8 rather than replacing invalid
    /// sequences. Import-map and script-element integrity are checked against
    /// these UTF-8 bytes.
    pub body: String,
    /// Response Content-Type, including any optional parameters.
    pub content_type: String,
    /// Final URL after redirects. Loaders must populate this when a redirect
    /// occurred so integrity checks can validate the final response origin.
    pub final_url: Option<String>,
}

/// A fetched resource together with the host's CORS validation result.
///
/// `cors_validated` may only be true when the host performed the CORS check
/// for the request, including every redirect in the response chain.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScriptResourceFetchResponse {
    pub response: ScriptResourceResponse,
    pub cors_validated: bool,
}

/// Failure to obtain an external script resource.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ScriptResourceError {
    InvalidUrl(String),
    Blocked(String),
    NotFound(String),
    Failed(String),
    TooLarge { limit: usize },
}

/// Completion callback for a host-managed external resource request.
///
/// The callback is `Send` so a host loader can transfer it to its own
/// bounded worker pool or asynchronous runtime.
pub type ScriptResourceCompletion =
    Box<dyn FnOnce(Result<ScriptResourceResponse, ScriptResourceError>) + Send + 'static>;

/// Completion callback for a fetch that includes CORS validation metadata.
pub type ScriptResourceFetchCompletion =
    Box<dyn FnOnce(Result<ScriptResourceFetchResponse, ScriptResourceError>) + Send + 'static>;

/// Trusted host-provided loader for external script resources.
///
/// Implementations must enforce their own scheme, origin, redirect, timeout,
/// and network-access policies. They must also enforce `request.max_bytes`
/// while reading the resource, returning `ScriptResourceError::TooLarge`
/// rather than buffering an oversized response.
/// Successful response bodies must be decoded as strict UTF-8 without lossy
/// replacement or text normalization. SRI verification hashes their UTF-8 bytes.
/// For redirected responses, `final_url` must identify the final response URL.
///
/// Katz checks the returned body size again as a defensive measure, but that
/// post-load check cannot prevent allocations already performed by the loader.
/// Page JavaScript never receives this capability.
pub trait ScriptResourceLoader: std::fmt::Debug {
    fn load(
        &self,
        request: &ScriptResourceRequest,
    ) -> Result<ScriptResourceResponse, ScriptResourceError>;

    /// Load a script using explicit Fetch mode and credentials settings.
    ///
    /// The default implementation preserves compatibility with existing
    /// loaders, but does not claim that a CORS check was performed.
    /// Hosts supporting cross-origin scripts must override this method and
    /// set `cors_validated` to true only after successful CORS validation,
    /// including all redirect responses.
    fn load_with_options(
        &self,
        request: &ScriptResourceRequest,
        _options: &ScriptResourceFetchOptions,
    ) -> Result<ScriptResourceFetchResponse, ScriptResourceError> {
        Ok(ScriptResourceFetchResponse {
            response: self.load(request)?,
            cors_validated: false,
        })
    }

    /// Start loading a resource without requiring the caller to wait.
    ///
    /// Implementations may override this method to dispatch work to a bounded
    /// host-managed executor. On `Ok(())`, the completion callback must be
    /// invoked exactly once, either immediately or when the request finishes.
    /// On `Err`, the callback must not be invoked.
    ///
    /// The default implementation is synchronous for compatibility with
    /// existing loaders. It should be overridden by hosts that support
    /// genuinely nonblocking async/defer resource loading.
    fn start_load(
        &self,
        request: &ScriptResourceRequest,
        completion: ScriptResourceCompletion,
    ) -> Result<(), ScriptResourceError> {
        completion(self.load(request));
        Ok(())
    }

    /// Start a fetch with explicit mode and credentials settings.
    ///
    /// The default implementation preserves legacy asynchronous loaders,
    /// but cannot establish CORS validation. Hosts supporting asynchronous
    /// cross-origin CORS requests must override this method as well as
    /// `load_with_options`.
    fn start_load_with_options(
        &self,
        request: &ScriptResourceRequest,
        _options: &ScriptResourceFetchOptions,
        completion: ScriptResourceFetchCompletion,
    ) -> Result<(), ScriptResourceError> {
        self.start_load(
            request,
            Box::new(move |result| {
                completion(result.map(|response| ScriptResourceFetchResponse {
                    response,
                    cors_validated: false,
                }));
            }),
        )
    }
}

const MAX_ACTIVE_DOM_TIMERS: usize = 10_000;
const MAX_DOM_TIMER_CALLBACKS_PER_TURN: usize = 1_000;
const MAX_DOM_TIMER_DELAY_MS: f64 = 2_147_483_647.0;

#[derive(Clone, Debug)]
struct DomTimer {
    id: u32,
    callback: JsValue,
    arguments: Vec<JsValue>,
    deadline: Instant,
    interval: Option<Duration>,
    animation_frame: bool,
}

#[derive(Debug, Default)]
struct DomTimerQueue {
    timers: Vec<DomTimer>,
    active_ids: HashSet<u32>,
    next_id: u32,
    time_origin: Option<Instant>,
}

fn schedule_dom_timer(
    timer_queue: &Rc<RefCell<DomTimerQueue>>,
    arguments: &[JsValue],
    repeating: bool,
    animation_frame: bool,
) -> Result<JsValue, JsError> {
    let callback = arguments
        .first()
        .cloned()
        .ok_or_else(|| JsError::Type("Timer callback must be callable".into()))?;

    if !matches!(callback, JsValue::Function(_) | JsValue::NativeFunction(_)) {
        return Err(JsError::Type("Timer callback must be callable".into()));
    }

    let delay = if animation_frame {
        // A modest frame interval gives the GUI event loop time to render.
        Duration::from_millis(16)
    } else {
        let requested_delay = arguments.get(1).map(JsValue::to_number).unwrap_or(0.0);

        let delay_ms = if requested_delay.is_nan() || requested_delay <= 0.0 {
            0
        } else if requested_delay.is_infinite() {
            MAX_DOM_TIMER_DELAY_MS as u64
        } else {
            requested_delay.min(MAX_DOM_TIMER_DELAY_MS).trunc() as u64
        };

        // Repeating zero-delay timers must yield to the event loop.
        Duration::from_millis(if repeating { delay_ms.max(1) } else { delay_ms })
    };

    let mut queue = timer_queue
        .try_borrow_mut()
        .map_err(|_| JsError::Type("Timer queue is already borrowed".into()))?;

    if queue.active_ids.len() >= MAX_ACTIVE_DOM_TIMERS {
        return Err(JsError::LimitExceeded("active DOM timers"));
    }

    let mut allocated_id = None;
    for _ in 0..=queue.active_ids.len() {
        let candidate = queue.next_id.max(1);
        queue.next_id = candidate.wrapping_add(1).max(1);
        if !queue.active_ids.contains(&candidate) {
            allocated_id = Some(candidate);
            break;
        }
    }

    let id = allocated_id.ok_or(JsError::LimitExceeded("DOM timer identifiers"))?;

    queue.active_ids.insert(id);
    queue.timers.push(DomTimer {
        id,
        callback,
        arguments: if animation_frame {
            Vec::new()
        } else {
            arguments.get(2..).unwrap_or_default().to_vec()
        },
        deadline: Instant::now() + delay,
        interval: repeating.then_some(delay),
        animation_frame,
    });

    Ok(JsValue::Number(id as f64))
}

fn clear_dom_timer(
    timer_queue: &Rc<RefCell<DomTimerQueue>>,
    arguments: &[JsValue],
) -> Result<JsValue, JsError> {
    let requested_id = arguments.first().map(JsValue::to_number).unwrap_or(0.0);

    if requested_id.is_finite() && requested_id >= 1.0 && requested_id <= u32::MAX as f64 {
        let id = requested_id as u32;
        let mut queue = timer_queue
            .try_borrow_mut()
            .map_err(|_| JsError::Type("Timer queue is already borrowed".into()))?;
        queue.active_ids.remove(&id);
        queue.timers.retain(|timer| timer.id != id);
    }

    Ok(JsValue::Undefined)
}

const MAX_MESSAGE_PORT_PENDING_MESSAGES: usize = 10_000;

#[derive(Clone, Debug)]
struct DomMessagePortListener {
    callback: JsValue,
}

#[derive(Debug)]
struct DomMessagePortState {
    peer: Weak<RefCell<DomMessagePortState>>,
    owner: Weak<MessagePortHost>,
    pending_messages: VecDeque<JsValue>,
    listeners: Vec<DomMessagePortListener>,
    onmessage: Option<JsValue>,
    started: bool,
    closed: bool,
    task_scheduled: bool,
}

#[derive(Debug)]
struct MessagePortHost {
    state: Rc<RefCell<DomMessagePortState>>,
    scheduler: Rc<RefCell<DomTimerQueue>>,
    environment: Weak<DomEnvironment>,
}

#[derive(Debug)]
struct MessageChannelHost {
    port1: Rc<MessagePortHost>,
    port2: Rc<MessagePortHost>,
    prototype: JsValue,
}

#[derive(Debug)]
struct MessagePortMessageEventHost {
    data: JsValue,
    target: JsValue,
    environment: Weak<DomEnvironment>,
}

impl HostObject for MessageChannelHost {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn prototype(&self) -> Option<JsValue> {
        Some(self.prototype.clone())
    }

    fn get(&self, property: &str) -> Result<JsValue, JsError> {
        match property {
            "port1" => {
                let port: Rc<dyn HostObject> = self.port1.clone();
                Ok(JsValue::HostObject(port))
            }
            "port2" => {
                let port: Rc<dyn HostObject> = self.port2.clone();
                Ok(JsValue::HostObject(port))
            }
            _ => Ok(JsValue::Undefined),
        }
    }

    fn set(&self, property: &str, _value: JsValue) -> Result<(), JsError> {
        Err(JsError::Type(format!(
            "Cannot assign to read-only MessageChannel property '{property}'"
        )))
    }

    fn has_property(&self, property: &str) -> Result<bool, JsError> {
        Ok(matches!(property, "port1" | "port2"))
    }
}

impl HostObject for MessagePortHost {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn prototype(&self) -> Option<JsValue> {
        let environment = self.environment.upgrade()?;
        let prototypes = environment.interface_prototypes.try_borrow().ok()?;
        prototypes.event_target.clone()
    }

    fn get(&self, property: &str) -> Result<JsValue, JsError> {
        match property {
            "onmessage" => Ok(self
                .state
                .try_borrow()
                .map_err(|_| JsError::Type("MessagePort is already borrowed".into()))?
                .onmessage
                .clone()
                .unwrap_or(JsValue::Undefined)),

            "onmessageerror" => Ok(JsValue::Undefined),

            "postMessage" => {
                let state = self.state.clone();
                Ok(JsValue::native_function("postMessage", move |arguments| {
                    post_message_from_port(&state, arguments)
                }))
            }

            "start" => {
                let state = self.state.clone();
                Ok(JsValue::native_function("start", move |_arguments| {
                    start_message_port(&state)?;
                    Ok(JsValue::Undefined)
                }))
            }

            "close" => {
                let state = self.state.clone();
                Ok(JsValue::native_function("close", move |_arguments| {
                    close_message_port(&state)?;
                    Ok(JsValue::Undefined)
                }))
            }

            "addEventListener" => {
                let state = self.state.clone();
                Ok(JsValue::native_function(
                    "addEventListener",
                    move |arguments| {
                        add_message_port_listener(&state, arguments)?;
                        Ok(JsValue::Undefined)
                    },
                ))
            }

            "removeEventListener" => {
                let state = self.state.clone();
                Ok(JsValue::native_function(
                    "removeEventListener",
                    move |arguments| {
                        remove_message_port_listener(&state, arguments)?;
                        Ok(JsValue::Undefined)
                    },
                ))
            }

            _ => Ok(JsValue::Undefined),
        }
    }

    fn set(&self, property: &str, value: JsValue) -> Result<(), JsError> {
        if property != "onmessage" {
            return Err(JsError::Type(format!(
                "Cannot assign to MessagePort property '{property}'"
            )));
        }

        let callback = match value {
            JsValue::Undefined | JsValue::Null => None,
            value @ (JsValue::Function(_) | JsValue::NativeFunction(_)) => Some(value),
            _ => {
                return Err(JsError::Type(
                    "MessagePort.onmessage must be callable or null".into(),
                ));
            }
        };

        {
            let mut state = self
                .state
                .try_borrow_mut()
                .map_err(|_| JsError::Type("MessagePort is already borrowed".into()))?;

            if callback.is_some() && !state.closed {
                // Assigning onmessage implicitly starts a MessagePort.
                state.started = true;
            }
            state.onmessage = callback;
        }

        schedule_message_port_delivery_for_state(&self.state)
    }

    fn delete(&self, property: &str) -> Result<bool, JsError> {
        if property == "onmessage" {
            self.state
                .try_borrow_mut()
                .map_err(|_| JsError::Type("MessagePort is already borrowed".into()))?
                .onmessage = None;
            return Ok(true);
        }

        Ok(false)
    }

    fn has_property(&self, property: &str) -> Result<bool, JsError> {
        Ok(matches!(
            property,
            "onmessage"
                | "onmessageerror"
                | "postMessage"
                | "start"
                | "close"
                | "addEventListener"
                | "removeEventListener"
        ))
    }
}

impl HostObject for MessagePortMessageEventHost {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn prototype(&self) -> Option<JsValue> {
        let environment = self.environment.upgrade()?;
        let prototypes = environment.interface_prototypes.try_borrow().ok()?;
        prototypes.event.clone()
    }

    fn get(&self, property: &str) -> Result<JsValue, JsError> {
        match property {
            "data" => Ok(self.data.clone()),
            "type" => Ok(JsValue::String("message".into())),
            "target" | "currentTarget" | "srcElement" => Ok(self.target.clone()),
            "origin" | "lastEventId" => Ok(JsValue::String(String::new())),
            "source" => Ok(JsValue::Null),
            "ports" => JsValue::array(Vec::new()),
            "bubbles" | "cancelable" | "defaultPrevented" | "isTrusted" => {
                Ok(JsValue::Boolean(false))
            }
            "eventPhase" => Ok(JsValue::Number(2.0)),
            _ => Ok(JsValue::Undefined),
        }
    }

    fn set(&self, property: &str, _value: JsValue) -> Result<(), JsError> {
        Err(JsError::Type(format!(
            "Cannot assign to MessageEvent property '{property}'"
        )))
    }

    fn has_property(&self, property: &str) -> Result<bool, JsError> {
        Ok(matches!(
            property,
            "data"
                | "type"
                | "target"
                | "currentTarget"
                | "srcElement"
                | "origin"
                | "lastEventId"
                | "source"
                | "ports"
                | "bubbles"
                | "cancelable"
                | "defaultPrevented"
                | "isTrusted"
                | "eventPhase"
        ))
    }
}

fn create_message_channel(
    scheduler: Rc<RefCell<DomTimerQueue>>,
    environment: &Rc<DomEnvironment>,
    prototype: JsValue,
) -> JsValue {
    let state1 = Rc::new(RefCell::new(DomMessagePortState {
        peer: Weak::new(),
        owner: Weak::new(),
        pending_messages: VecDeque::new(),
        listeners: Vec::new(),
        onmessage: None,
        started: false,
        closed: false,
        task_scheduled: false,
    }));

    let state2 = Rc::new(RefCell::new(DomMessagePortState {
        peer: Weak::new(),
        owner: Weak::new(),
        pending_messages: VecDeque::new(),
        listeners: Vec::new(),
        onmessage: None,
        started: false,
        closed: false,
        task_scheduled: false,
    }));

    let port1 = Rc::new(MessagePortHost {
        state: state1.clone(),
        scheduler: scheduler.clone(),
        environment: Rc::downgrade(environment),
    });

    let port2 = Rc::new(MessagePortHost {
        state: state2.clone(),
        scheduler,
        environment: Rc::downgrade(environment),
    });

    {
        let mut first = state1.borrow_mut();
        first.peer = Rc::downgrade(&state2);
        first.owner = Rc::downgrade(&port1);
    }
    {
        let mut second = state2.borrow_mut();
        second.peer = Rc::downgrade(&state1);
        second.owner = Rc::downgrade(&port2);
    }

    JsValue::HostObject(Rc::new(MessageChannelHost {
        port1,
        port2,
        prototype,
    }))
}

fn schedule_message_port_delivery_for_state(
    state: &Rc<RefCell<DomMessagePortState>>,
) -> Result<(), JsError> {
    let owner = state
        .try_borrow()
        .map_err(|_| JsError::Type("MessagePort is already borrowed".into()))?
        .owner
        .upgrade();

    match owner {
        Some(port) => schedule_message_port_delivery(&port),
        None => Ok(()),
    }
}

fn schedule_message_port_delivery(port: &Rc<MessagePortHost>) -> Result<(), JsError> {
    let should_schedule = {
        let mut state = port
            .state
            .try_borrow_mut()
            .map_err(|_| JsError::Type("MessagePort is already borrowed".into()))?;

        if state.closed
            || !state.started
            || state.pending_messages.is_empty()
            || state.task_scheduled
        {
            false
        } else {
            state.task_scheduled = true;
            true
        }
    };

    if !should_schedule {
        return Ok(());
    }

    let weak_port = Rc::downgrade(port);
    let callback =
        JsValue::native_function_with_context("MessagePortDispatch", move |_arguments, context| {
            match weak_port.upgrade() {
                Some(port) => dispatch_message_port_task(&port, context),
                None => Ok(JsValue::Undefined),
            }
        });

    let arguments = [callback, JsValue::Number(0.0)];
    if let Err(error) = schedule_dom_timer(&port.scheduler, &arguments, false, false) {
        if let Ok(mut state) = port.state.try_borrow_mut() {
            state.task_scheduled = false;
        }
        return Err(error);
    }

    Ok(())
}

fn post_message_from_port(
    sender: &Rc<RefCell<DomMessagePortState>>,
    arguments: &[JsValue],
) -> Result<JsValue, JsError> {
    let message = arguments.first().cloned().unwrap_or(JsValue::Undefined);

    let peer = {
        let state = sender
            .try_borrow()
            .map_err(|_| JsError::Type("MessagePort is already borrowed".into()))?;

        if state.closed {
            return Ok(JsValue::Undefined);
        }

        state.peer.upgrade()
    };

    let Some(peer) = peer else {
        return Ok(JsValue::Undefined);
    };

    let peer_port = {
        let mut state = peer
            .try_borrow_mut()
            .map_err(|_| JsError::Type("MessagePort peer is already borrowed".into()))?;

        if state.closed {
            return Ok(JsValue::Undefined);
        }

        if state.pending_messages.len() >= MAX_MESSAGE_PORT_PENDING_MESSAGES {
            return Err(JsError::LimitExceeded("MessagePort pending messages"));
        }

        // Values are retained within this runtime. Full structured cloning and
        // transferable objects are intentionally outside this implementation.
        state.pending_messages.push_back(message);
        state.owner.upgrade()
    };

    if let Some(port) = peer_port {
        schedule_message_port_delivery(&port)?;
    }

    Ok(JsValue::Undefined)
}

fn start_message_port(state: &Rc<RefCell<DomMessagePortState>>) -> Result<(), JsError> {
    {
        let mut state = state
            .try_borrow_mut()
            .map_err(|_| JsError::Type("MessagePort is already borrowed".into()))?;
        if state.closed {
            return Ok(());
        }
        state.started = true;
    }

    schedule_message_port_delivery_for_state(state)
}

fn close_message_port(state: &Rc<RefCell<DomMessagePortState>>) -> Result<(), JsError> {
    let mut state = state
        .try_borrow_mut()
        .map_err(|_| JsError::Type("MessagePort is already borrowed".into()))?;

    state.closed = true;
    state.pending_messages.clear();
    state.listeners.clear();
    state.onmessage = None;
    Ok(())
}

fn add_message_port_listener(
    state: &Rc<RefCell<DomMessagePortState>>,
    arguments: &[JsValue],
) -> Result<(), JsError> {
    let event_type = arguments
        .first()
        .map(JsValue::to_js_string)
        .unwrap_or_default();

    if event_type != "message" {
        return Ok(());
    }

    let Some(callback) = arguments.get(1).cloned() else {
        return Ok(());
    };

    if !matches!(callback, JsValue::Function(_) | JsValue::NativeFunction(_)) {
        return Ok(());
    }

    {
        let mut state = state
            .try_borrow_mut()
            .map_err(|_| JsError::Type("MessagePort is already borrowed".into()))?;

        if state.closed {
            return Ok(());
        }

        if !state
            .listeners
            .iter()
            .any(|listener| listener.callback == callback)
        {
            state.listeners.push(DomMessagePortListener { callback });
        }

        // Registering a message listener implicitly starts the port.
        state.started = true;
    }

    schedule_message_port_delivery_for_state(state)
}

fn remove_message_port_listener(
    state: &Rc<RefCell<DomMessagePortState>>,
    arguments: &[JsValue],
) -> Result<(), JsError> {
    let event_type = arguments
        .first()
        .map(JsValue::to_js_string)
        .unwrap_or_default();

    if event_type != "message" {
        return Ok(());
    }

    let Some(callback) = arguments.get(1) else {
        return Ok(());
    };

    state
        .try_borrow_mut()
        .map_err(|_| JsError::Type("MessagePort is already borrowed".into()))?
        .listeners
        .retain(|listener| listener.callback != *callback);

    Ok(())
}

fn dispatch_message_port_task(
    port: &Rc<MessagePortHost>,
    context: &mut CallContext<'_>,
) -> Result<JsValue, JsError> {
    let (message, onmessage, listeners) = {
        let mut state = port
            .state
            .try_borrow_mut()
            .map_err(|_| JsError::Type("MessagePort is already borrowed".into()))?;

        state.task_scheduled = false;

        if state.closed || !state.started {
            (None, None, Vec::new())
        } else {
            (
                state.pending_messages.pop_front(),
                state.onmessage.clone(),
                state
                    .listeners
                    .iter()
                    .map(|listener| listener.callback.clone())
                    .collect::<Vec<_>>(),
            )
        }
    };

    let Some(message) = message else {
        return Ok(JsValue::Undefined);
    };

    let target: Rc<dyn HostObject> = port.clone();
    let event = JsValue::HostObject(Rc::new(MessagePortMessageEventHost {
        data: message,
        target: JsValue::HostObject(target),
        environment: port.environment.clone(),
    }));

    let mut first_error = None;

    if let Some(callback) = onmessage {
        if let Err(error) = context.call_value(callback, vec![event.clone()]) {
            first_error = Some(error);
        }
    }

    for callback in listeners {
        if let Err(error) = context.call_value(callback, vec![event.clone()]) {
            if first_error.is_none() {
                first_error = Some(error);
            }
        }
    }

    // Queue the next message separately to preserve FIFO task delivery.
    if let Err(error) = schedule_message_port_delivery(port) {
        if first_error.is_none() {
            first_error = Some(error);
        }
    }

    match first_error {
        Some(error) => Err(error),
        None => Ok(JsValue::Undefined),
    }
}

/// A JavaScript runtime connected to one shared Katz DOM document.
///
/// Node handles are opaque to JavaScript. Repeated retrieval of the same
/// node reuses its wrapper, preserving JavaScript object identity.
pub struct KatzDomRuntime {
    runtime: JsRuntime,
    environment: Rc<DomEnvironment>,
    _events: Rc<EventRegistry>,
    timer_queue: Rc<RefCell<DomTimerQueue>>,
    scripting_enabled: bool,
    parser_script_report: Option<ScriptExecutionReport>,
}

impl KatzDomRuntime {
    /// Evaluate JavaScript with access to the `document` host object.
    pub fn evaluate(&mut self, source: &str) -> Result<JsValue, JsError> {
        self.evaluate_with_mutation_observers(source)
    }

    fn evaluate_with_mutation_observers(&mut self, source: &str) -> Result<JsValue, JsError> {
        let result = self.runtime.evaluate(source);
        self.deliver_mutation_observers();
        result
    }

    fn deliver_mutation_observers(&mut self) {
        let mut callbacks_delivered = 0usize;

        while callbacks_delivered < MAX_MUTATION_CALLBACKS_PER_CHECKPOINT {
            let observers = self
                .environment
                .mutation_observers
                .try_borrow()
                .map(|registered| {
                    registered
                        .iter()
                        .filter_map(Weak::upgrade)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();

            let mut delivered_this_round = false;

            for observer in observers {
                if callbacks_delivered >= MAX_MUTATION_CALLBACKS_PER_CHECKPOINT {
                    break;
                }

                let (callback, records) = {
                    let Ok(mut state) = observer.state.try_borrow_mut() else {
                        continue;
                    };

                    if state.records.is_empty() {
                        continue;
                    }

                    (state.callback.clone(), std::mem::take(&mut state.records))
                };

                let records_value = match mutation_records_value(&self.environment, records) {
                    Ok(value) => value,
                    Err(error) => {
                        eprintln!("Could not create MutationRecord objects: {error:?}");
                        continue;
                    }
                };

                let observer_value: JsValue = {
                    let host: Rc<dyn HostObject> = observer;
                    JsValue::HostObject(host)
                };

                callbacks_delivered += 1;
                delivered_this_round = true;

                if let Err(error) = self
                    .runtime
                    .call_value(callback, vec![records_value, observer_value])
                {
                    eprintln!("MutationObserver callback failed: {error:?}");
                }
            }

            if !delivered_this_round {
                break;
            }
        }
    }

    /// Execute supported classic scripts in document order.
    ///
    /// External classic scripts are loaded only through the configured
    /// trusted resource loader. Script failures are recorded without
    /// preventing later scripts from running.
    pub fn execute_inline_scripts(&mut self) -> Result<ScriptExecutionReport, JsError> {
        if let Some(mut report) = self.parser_script_report.take() {
            self.drain_parser_resource_completions(None, &mut report, false);
            return Ok(report);
        }

        let script_ids = {
            let document = borrow_document(&self.environment)?;
            collect_html_script_nodes(&document)
        };

        let mut report = ScriptExecutionReport {
            discovered: script_ids.len(),
            ..ScriptExecutionReport::default()
        };

        for (index, id) in script_ids.into_iter().enumerate() {
            if self.environment.attempted_scripts.borrow().contains(&id) {
                report.skipped += 1;
                continue;
            }

            let data = {
                let document = borrow_document(&self.environment)?;
                inline_script_data(&document, id)
            };

            let data = match data {
                Ok(data) => data,
                Err(error) => {
                    report.errors.push(ScriptExecutionError {
                        script_index: index + 1,
                        error,
                    });
                    continue;
                }
            };

            if !self.scripting_enabled || !data.connected || !data.classic_type {
                report.skipped += 1;
                continue;
            }

            self.environment.attempted_scripts.borrow_mut().insert(id);

            let script_source = match data.src.as_deref() {
                Some(src) => match load_external_script_source(
                    &self.environment,
                    src,
                    data.integrity.as_deref(),
                    None,
                    script_resource_fetch_options(data.crossorigin.as_deref(), false),
                ) {
                    Ok(source) => source,
                    Err(error) => {
                        report.errors.push(ScriptExecutionError {
                            script_index: index + 1,
                            error,
                        });
                        continue;
                    }
                },
                None => data.inline_source,
            };

            match self.evaluate_with_mutation_observers(&script_source) {
                Ok(_) => report.executed += 1,
                Err(error) => report.errors.push(ScriptExecutionError {
                    script_index: index + 1,
                    error,
                }),
            }
        }

        Ok(report)
    }

    fn start_parser_external_script_load(
        &self,
        src: &str,
        script_index: usize,
        kind: ParserResourceKind,
        base_url: Option<String>,
        integrity: Option<String>,
        crossorigin: Option<String>,
    ) -> Result<(), JsError> {
        let fetch_options = script_resource_fetch_options(
            crossorigin.as_deref(),
            matches!(
                kind,
                ParserResourceKind::ModuleAsync | ParserResourceKind::ModuleDefer
            ),
        );

        let loader = self
            .environment
            .script_resource_loader
            .as_ref()
            .ok_or_else(|| {
                JsError::Type("No external script resource loader is configured".into())
            })?;

        let request_base_url = base_url.or_else(|| self.environment.document_base_url.clone());

        let requested_url = if matches!(
            kind,
            ParserResourceKind::ModuleAsync | ParserResourceKind::ModuleDefer
        ) || fetch_options.mode == ScriptResourceRequestMode::Cors
            || has_sri_metadata(integrity.as_deref())
        {
            Some(resolve_external_module_url(
                src,
                request_base_url.as_deref(),
            )?)
        } else {
            None
        };

        let request = ScriptResourceRequest {
            src: src.to_owned(),
            origin: serialized_document_origin(self.environment.document_base_url.as_deref()),
            base_url: request_base_url,
            max_bytes: MAX_SCRIPT_RESOURCE_BYTES,
        };

        let sender = self.environment.resource_completion_sender.clone();
        let completion: ScriptResourceFetchCompletion = Box::new(move |result| {
            let _ = sender.send(ParserResourceCompletionMessage {
                script_index,
                kind,
                requested_url,
                integrity,
                fetch_options,
                result,
            });
        });

        loader
            .start_load_with_options(&request, &fetch_options, completion)
            .map_err(script_resource_error_to_js_error)
    }

    fn process_parser_resource_completion(
        &mut self,
        completion: ParserResourceCompletionMessage,
        mut parser_document: Option<&mut Document>,
        report: &mut ScriptExecutionReport,
        count_async_discovered: bool,
    ) {
        let is_module = matches!(
            completion.kind,
            ParserResourceKind::ModuleAsync | ParserResourceKind::ModuleDefer
        );

        let fetch_options = completion.fetch_options;
        let requested_url = completion.requested_url.clone();
        let integrity = completion.integrity.clone();
        let document_url = self.environment.document_base_url.clone();

        let source_result = completion
            .result
            .map_err(script_resource_error_to_js_error)
            .and_then(|fetched| {
                let ScriptResourceFetchResponse {
                    mut response,
                    cors_validated,
                } = fetched;

                if is_module {
                    validate_external_module_response_metadata(
                        &response,
                        MAX_SCRIPT_RESOURCE_BYTES,
                    )?;

                    if response.final_url.is_none() {
                        response.final_url = requested_url.clone();
                    }
                } else {
                    validate_external_script_response_metadata(
                        &response,
                        MAX_SCRIPT_RESOURCE_BYTES,
                    )?;
                }

                verify_script_resource_response(
                    &response,
                    &fetch_options,
                    cors_validated,
                    requested_url.as_deref(),
                    document_url.as_deref(),
                    integrity.as_deref(),
                )?;

                Ok(response)
            });

        match completion.kind {
            ParserResourceKind::Defer | ParserResourceKind::ModuleDefer => {
                let mut deferred_scripts = self.environment.deferred_scripts.borrow_mut();

                if let Some(deferred) = deferred_scripts
                    .iter_mut()
                    .find(|script| script.script_index == completion.script_index)
                {
                    deferred.fetch_options = fetch_options;
                    deferred.result = Some(source_result);
                } else {
                    report.errors.push(ScriptExecutionError {
                        script_index: completion.script_index,
                        error: JsError::Type(
                            "Deferred script completed without a pending queue entry".into(),
                        ),
                    });
                }
            }
            ParserResourceKind::Async | ParserResourceKind::ModuleAsync => {
                if count_async_discovered {
                    report.discovered += 1;
                }

                let source = match source_result {
                    Ok(source) => source,
                    Err(error) => {
                        report.errors.push(ScriptExecutionError {
                            script_index: completion.script_index,
                            error,
                        });
                        return;
                    }
                };

                // Execute JavaScript only on the runtime/parser thread.
                // During parsing, temporarily expose the parser's in-progress
                // document; after parsing, the shared document is already final.
                if let Some(document) = parser_document.as_mut() {
                    let mut shared_document = self.environment.document.borrow_mut();
                    std::mem::swap(&mut *shared_document, &mut **document);
                }

                // Async scripts never receive parser document.write access.
                let previous_parser_input = self.environment.parser_input.replace(None);
                let evaluation = if is_module {
                    evaluate_module_response(
                        &mut self.runtime,
                        &self.environment,
                        source,
                        fetch_options,
                    )
                } else {
                    self.evaluate_with_mutation_observers(&source.body)
                        .map(|_| ())
                };
                self.environment.parser_input.replace(previous_parser_input);

                if let Some(document) = parser_document.as_mut() {
                    let mut shared_document = self.environment.document.borrow_mut();
                    std::mem::swap(&mut *shared_document, &mut **document);
                }

                match evaluation {
                    Ok(_) => report.executed += 1,
                    Err(error) => report.errors.push(ScriptExecutionError {
                        script_index: completion.script_index,
                        error,
                    }),
                }
            }
        }
    }

    fn drain_parser_resource_completions(
        &mut self,
        mut parser_document: Option<&mut Document>,
        report: &mut ScriptExecutionReport,
        count_async_discovered: bool,
    ) {
        loop {
            let completion = self
                .environment
                .resource_completion_receiver
                .borrow_mut()
                .try_recv();

            match completion {
                Ok(completion) => self.process_parser_resource_completion(
                    completion,
                    parser_document.as_deref_mut(),
                    report,
                    count_async_discovered,
                ),
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            }
        }
    }

    fn finish_deferred_scripts(&mut self, report: &mut ScriptExecutionReport) {
        // Process any resources that completed at the final parser checkpoint.
        self.drain_parser_resource_completions(None, report, false);

        // A document with defer scripts waits for their resources, but async
        // completions received during that wait still execute immediately.
        loop {
            let has_pending = self
                .environment
                .deferred_scripts
                .borrow()
                .iter()
                .any(|script| script.result.is_none());

            if !has_pending {
                break;
            }

            let completion = self
                .environment
                .resource_completion_receiver
                .borrow_mut()
                .recv();

            match completion {
                Ok(completion) => {
                    self.process_parser_resource_completion(completion, None, report, false)
                }
                Err(_) => {
                    let mut deferred_scripts = self.environment.deferred_scripts.borrow_mut();

                    for deferred in deferred_scripts.iter_mut() {
                        if deferred.result.is_none() {
                            deferred.result = Some(Err(JsError::Type(
                                "Resource completion channel closed before deferred script finished"
                                    .into(),
                            )));
                        }
                    }
                    break;
                }
            }
        }

        // Drain async work that may have completed alongside the final defer.
        self.drain_parser_resource_completions(None, report, false);

        let deferred_scripts = std::mem::take(&mut *self.environment.deferred_scripts.borrow_mut());

        // Deferred classic scripts execute in parser encounter order, not
        // in resource completion order.
        for deferred in deferred_scripts {
            let source = match deferred.result {
                Some(Ok(source)) => source,
                Some(Err(error)) => {
                    report.errors.push(ScriptExecutionError {
                        script_index: deferred.script_index,
                        error,
                    });
                    continue;
                }
                None => {
                    report.errors.push(ScriptExecutionError {
                        script_index: deferred.script_index,
                        error: JsError::Type(
                            "Deferred script finished without a resource result".into(),
                        ),
                    });
                    continue;
                }
            };

            let evaluation = if deferred.module {
                evaluate_module_response(
                    &mut self.runtime,
                    &self.environment,
                    source,
                    deferred.fetch_options,
                )
            } else {
                self.evaluate_with_mutation_observers(&source.body)
                    .map(|_| ())
            };

            match evaluation {
                Ok(_) => report.executed += 1,
                Err(error) => report.errors.push(ScriptExecutionError {
                    script_index: deferred.script_index,
                    error,
                }),
            }
        }
    }

    fn execute_parser_inline_script(
        &mut self,
        parser_document: &mut Document,
        id: NodeId,
        parser_input: &ParserInput,
        report: &mut ScriptExecutionReport,
    ) {
        let script_index = report.discovered + 1;
        report.discovered += 1;

        if self.environment.attempted_scripts.borrow().contains(&id) {
            report.skipped += 1;
            return;
        }

        self.environment.attempted_scripts.borrow_mut().insert(id);

        let data = match inline_script_data(parser_document, id) {
            Ok(data) => data,
            Err(error) => {
                report.errors.push(ScriptExecutionError {
                    script_index,
                    error,
                });
                return;
            }
        };

        if !self.scripting_enabled || !data.connected {
            report.skipped += 1;
            return;
        }

        if data.import_map_type {
            if data.src.is_some() {
                report.skipped += 1;
                report.errors.push(ScriptExecutionError {
                    script_index,
                    error: JsError::Type(
                        "External import map scripts are not supported; provide an inline import map".into(),
                    ),
                });
                return;
            }

            let base_url = match import_map_base_url(&self.environment, parser_document) {
                Ok(base_url) => base_url,
                Err(error) => {
                    report.skipped += 1;
                    report.errors.push(ScriptExecutionError {
                        script_index,
                        error,
                    });
                    return;
                }
            };

            match parse_import_map(&data.inline_source, &base_url) {
                Ok(import_map) => {
                    let resolved = self.environment.resolved_module_set.borrow();
                    self.environment
                        .import_map
                        .borrow_mut()
                        .merge(import_map, &resolved);
                    // Import maps are metadata, not executable JavaScript.
                    report.skipped += 1;
                }
                Err(error) => {
                    report.skipped += 1;
                    report.errors.push(ScriptExecutionError {
                        script_index,
                        error,
                    });
                }
            }
            return;
        }

        if data.module_type {
            let module_base_url = match effective_document_base_url(
                parser_document,
                self.environment.document_base_url.as_deref(),
            ) {
                Ok(url) => url,
                Err(error) => {
                    report.errors.push(ScriptExecutionError {
                        script_index,
                        error,
                    });
                    return;
                }
            };

            if data.async_attribute {
                let start_result = match data.src.as_deref() {
                    Some(src) => self.start_parser_external_script_load(
                        src,
                        script_index,
                        ParserResourceKind::ModuleAsync,
                        Some(module_base_url.clone()),
                        data.integrity.clone(),
                        data.crossorigin.clone(),
                    ),
                    None => self
                        .environment
                        .resource_completion_sender
                        .send(ParserResourceCompletionMessage {
                            script_index,
                            kind: ParserResourceKind::ModuleAsync,
                            requested_url: None,
                            integrity: None,
                            fetch_options: script_resource_fetch_options(
                                data.crossorigin.as_deref(),
                                true,
                            ),
                            result: Ok(ScriptResourceFetchResponse {
                                response: ScriptResourceResponse {
                                    body: data.inline_source.clone(),
                                    content_type: "text/javascript".to_owned(),
                                    final_url: Some(module_base_url.clone()),
                                },
                                cors_validated: false,
                            }),
                        })
                        .map_err(|_| {
                            JsError::Type("Module completion channel is unavailable".into())
                        }),
                };

                if let Err(error) = start_result {
                    report.errors.push(ScriptExecutionError {
                        script_index,
                        error,
                    });
                }
            } else {
                // Modules are deferred by default. Inline modules already
                // have their source; external modules complete through the
                // resource channel and join this same ordered queue.
                let initial_result = if data.src.is_none() {
                    Some(Ok(ScriptResourceResponse {
                        body: data.inline_source.clone(),
                        content_type: "text/javascript".to_owned(),
                        final_url: Some(module_base_url.clone()),
                    }))
                } else {
                    None
                };

                self.environment
                    .deferred_scripts
                    .borrow_mut()
                    .push(DeferredScript {
                        script_index,
                        module: true,
                        fetch_options: script_resource_fetch_options(
                            data.crossorigin.as_deref(),
                            true,
                        ),
                        result: initial_result,
                    });

                if let Some(src) = data.src.as_deref() {
                    if let Err(error) = self.start_parser_external_script_load(
                        src,
                        script_index,
                        ParserResourceKind::ModuleDefer,
                        Some(module_base_url.clone()),
                        data.integrity.clone(),
                        data.crossorigin.clone(),
                    ) {
                        if let Some(deferred) = self
                            .environment
                            .deferred_scripts
                            .borrow_mut()
                            .iter_mut()
                            .find(|script| script.script_index == script_index)
                        {
                            deferred.result = Some(Err(error));
                        }
                    }
                }
            }

            return;
        }

        if !data.classic_type {
            report.skipped += 1;
            return;
        }

        let is_external = data.src.is_some();
        let classic_has_integrity = has_sri_metadata(data.integrity.as_deref());
        let classic_fetch_options =
            script_resource_fetch_options(data.crossorigin.as_deref(), false);

        let classic_base_url = if is_external
            && (classic_has_integrity
                || classic_fetch_options.mode == ScriptResourceRequestMode::Cors)
        {
            match effective_document_base_url(
                parser_document,
                self.environment.document_base_url.as_deref(),
            ) {
                Ok(base_url) => Some(base_url),
                Err(error) => {
                    report.errors.push(ScriptExecutionError {
                        script_index,
                        error,
                    });
                    return;
                }
            }
        } else {
            None
        };

        let is_async = is_external && data.async_attribute;
        let is_deferred = is_external && !is_async && data.defer_attribute;

        if is_async {
            let src = data.src.as_deref().expect("external script has src");
            if let Err(error) = self.start_parser_external_script_load(
                src,
                script_index,
                ParserResourceKind::Async,
                classic_base_url.clone(),
                data.integrity.clone(),
                data.crossorigin.clone(),
            ) {
                report.errors.push(ScriptExecutionError {
                    script_index,
                    error,
                });
            }
            return;
        }

        if is_deferred {
            let src = data.src.as_deref().expect("external script has src");

            self.environment
                .deferred_scripts
                .borrow_mut()
                .push(DeferredScript {
                    script_index,
                    module: false,
                    fetch_options: script_resource_fetch_options(
                        data.crossorigin.as_deref(),
                        false,
                    ),
                    result: None,
                });

            if let Err(error) = self.start_parser_external_script_load(
                src,
                script_index,
                ParserResourceKind::Defer,
                classic_base_url.clone(),
                data.integrity.clone(),
                data.crossorigin.clone(),
            ) {
                if let Some(deferred) = self
                    .environment
                    .deferred_scripts
                    .borrow_mut()
                    .iter_mut()
                    .find(|script| script.script_index == script_index)
                {
                    deferred.result = Some(Err(error));
                }
            }
            return;
        }

        // Ordinary external classic scripts remain parser-blocking.
        let script_source = match data.src.as_deref() {
            Some(src) => match load_external_script_source(
                &self.environment,
                src,
                data.integrity.as_deref(),
                classic_base_url.as_deref(),
                classic_fetch_options,
            ) {
                Ok(source) => source,
                Err(error) => {
                    report.errors.push(ScriptExecutionError {
                        script_index,
                        error,
                    });
                    return;
                }
            },
            None => data.inline_source,
        };

        // Expose the parser's in-progress document to the script.
        {
            let mut shared_document = self.environment.document.borrow_mut();
            std::mem::swap(&mut *shared_document, parser_document);
        }

        // Async scripts must not receive the parser's document.write capability.
        let previous_parser_input = self.environment.parser_input.replace(if is_async {
            None
        } else {
            Some(parser_input.clone())
        });

        if std::env::var_os("KATZ_JS_DIAGNOSTICS").is_some() {
            eprintln!(
                "Katz JS script begin: index={script_index}, source_bytes={}",
                script_source.len()
            );
        }

        let evaluation = self.evaluate_with_mutation_observers(&script_source);

        self.environment.parser_input.replace(previous_parser_input);

        // Restore the parser's document, including mutations made by JS.
        {
            let mut shared_document = self.environment.document.borrow_mut();
            std::mem::swap(&mut *shared_document, parser_document);
        }

        match evaluation {
            Ok(_) => report.executed += 1,
            Err(error) => {
                if std::env::var_os("KATZ_JS_DIAGNOSTICS").is_some() {
                    let mut diagnostics = self.environment.script_source_diagnostics.borrow_mut();
                    record_script_source_diagnostic(&mut diagnostics, script_index, &script_source);
                }

                report.errors.push(ScriptExecutionError {
                    script_index,
                    error,
                });
            }
        }
    }

    /// Access the report produced while parsing, until it is consumed by
    /// `execute_inline_scripts`.
    pub fn parser_script_report(&self) -> Option<&ScriptExecutionReport> {
        self.parser_script_report.as_ref()
    }

    /// Take bounded source excerpts captured for failed scripts.
    ///
    /// Capture is enabled by setting the `KATZ_JS_DIAGNOSTICS` environment variable.
    pub fn take_script_source_diagnostics(&self) -> Vec<ScriptSourceDiagnostic> {
        std::mem::take(&mut *self.environment.script_source_diagnostics.borrow_mut())
    }

    /// Take the report for dynamically inserted scripts since the previous call.
    pub fn take_dynamic_script_report(&self) -> ScriptExecutionReport {
        std::mem::take(&mut *self.environment.dynamic_script_report.borrow_mut())
    }

    /// Process completed parser-inserted async resources after parsing.
    ///
    /// The embedding application should call this from its event loop whenever
    /// the host loader signals that resources may have completed.
    pub fn process_async_script_completions(&mut self) -> ScriptExecutionReport {
        let mut report = ScriptExecutionReport::default();
        self.drain_parser_resource_completions(None, &mut report, true);
        report
    }

    /// Execute timers whose deadlines have passed.
    ///
    /// Callbacks always execute on the thread that owns this DOM runtime.
    /// A fixed per-turn cap prevents chains of zero-delay timers from
    /// monopolizing the browser event loop.
    pub fn process_due_timers(&mut self) -> TimerExecutionReport {
        let mut report = TimerExecutionReport::default();
        let turn_started_at = Instant::now();

        for _ in 0..MAX_DOM_TIMER_CALLBACKS_PER_TURN {
            let timer = {
                let Ok(mut queue) = self.timer_queue.try_borrow_mut() else {
                    report
                        .errors
                        .push(JsError::Type("Timer queue is already borrowed".into()));
                    break;
                };

                let next_index = queue
                    .timers
                    .iter()
                    .enumerate()
                    .filter(|(_, timer)| timer.deadline <= turn_started_at)
                    .min_by_key(|(_, timer)| timer.deadline)
                    .map(|(index, _)| index);

                next_index.map(|index| queue.timers.remove(index))
            };

            let Some(timer) = timer else {
                break;
            };

            let callback_arguments = if timer.animation_frame {
                let time_origin = self
                    .timer_queue
                    .try_borrow()
                    .ok()
                    .and_then(|queue| queue.time_origin)
                    .unwrap_or(turn_started_at);
                let timestamp_ms = Instant::now()
                    .saturating_duration_since(time_origin)
                    .as_secs_f64()
                    * 1000.0;
                vec![JsValue::Number(timestamp_ms)]
            } else {
                timer.arguments.clone()
            };

            let result = self
                .runtime
                .call_value(timer.callback.clone(), callback_arguments);
            self.deliver_mutation_observers();
            report.executed += 1;
            if let Err(error) = result {
                report.errors.push(error);
            }

            let Ok(mut queue) = self.timer_queue.try_borrow_mut() else {
                report
                    .errors
                    .push(JsError::Type("Timer queue is already borrowed".into()));
                break;
            };

            if let Some(interval) = timer.interval {
                // clearTimeout and clearInterval are interchangeable. A
                // callback may cancel itself while it is being invoked.
                if queue.active_ids.contains(&timer.id) {
                    let mut next = timer;
                    next.deadline = Instant::now() + interval;
                    queue.timers.push(next);
                } else {
                    queue.active_ids.remove(&timer.id);
                }
            } else {
                queue.active_ids.remove(&timer.id);
            }
        }

        report
    }

    /// Return the earliest outstanding timer deadline, if any.
    pub fn next_timer_deadline(&self) -> Option<Instant> {
        self.timer_queue
            .try_borrow()
            .ok()?
            .timers
            .iter()
            .map(|timer| timer.deadline)
            .min()
    }

    /// Return live image elements, including detached elements retained by JavaScript.
    /// The browser host uses this to discover resources without adding network
    /// access to the DOM crate.
    pub fn image_resource_candidates(
        &self,
    ) -> Result<Vec<(NodeId, String, Option<String>)>, JsError> {
        let nodes = self
            .environment
            .nodes
            .try_borrow()
            .map_err(|_| JsError::Type("DOM node registry is already borrowed".into()))?;
        let document = borrow_document(&self.environment)?;
        let mut candidates = Vec::new();

        for (id, weak_node) in nodes.iter() {
            let Some(_live_wrapper) = weak_node.upgrade() else {
                continue;
            };
            let Some(element) = document.get(*id).and_then(|node| node.element()) else {
                continue;
            };

            if element.namespace != ElementNamespace::Html
                || !element.tag_name.eq_ignore_ascii_case("img")
            {
                continue;
            }

            let attribute = |name: &str| {
                element
                    .attributes
                    .iter()
                    .find(|a| a.name.eq_ignore_ascii_case(name))
                    .map(|a| a.value.clone())
            };

            let Some(src) = attribute("src") else {
                continue;
            };
            if src.trim().is_empty() {
                continue;
            }

            candidates.push((*id, src, attribute("crossorigin")));
        }

        Ok(candidates)
    }

    /// Record the decoded intrinsic dimensions for an image element.
    pub fn set_image_intrinsic_size(&self, id: NodeId, width: u32, height: u32) {
        self.environment
            .image_intrinsic_sizes
            .borrow_mut()
            .insert(id, (width, height));
    }

    /// Snapshot live 2D canvas surfaces for the renderer.
    ///
    /// Pixel buffers are copied so rendering never holds a borrow into the
    /// JavaScript runtime.
    pub fn canvas_surfaces_for_render(&self) -> Vec<(NodeId, u32, u32, Vec<u8>)> {
        let Ok(contexts) = self.environment.canvas_contexts.try_borrow() else {
            return Vec::new();
        };

        contexts
            .iter()
            .filter_map(|(node_id, context)| {
                let surface = context.surface.try_borrow().ok()?;
                Some((
                    *node_id,
                    surface.width,
                    surface.height,
                    surface.rgba.clone(),
                ))
            })
            .collect()
    }

    pub fn js_runtime(&self) -> &JsRuntime {
        &self.runtime
    }

    pub fn js_runtime_mut(&mut self) -> &mut JsRuntime {
        &mut self.runtime
    }

    /// Focus a connected DOM element through its normal JavaScript focus
    /// method, including registered blur and focus event listeners.
    pub fn focus_element(&mut self, id: NodeId) -> Result<(), JsError> {
        let is_connected_element = {
            let document = self.document();
            document
                .get(id)
                .is_some_and(|node| matches!(node.kind(), NodeKind::Element(_)))
                && document.is_connected(id)
        };

        if !is_connected_element {
            return Err(JsError::Type(
                "focus_element requires a connected element".into(),
            ));
        }

        let node = wrap_node(&self.environment, id)?;
        let JsValue::HostObject(host) = node else {
            return Err(JsError::Type("DOM element wrapper is unavailable".into()));
        };

        let focus = host.get("focus")?;
        self.runtime.call_value(focus, Vec::new())?;

        Ok(())
    }

    /// Dispatch a non-bubbling image resource event. Image elements created
    /// with new Image() may still be detached when their resource completes.
    pub fn dispatch_image_resource_event(
        &mut self,
        target: NodeId,
        event_type: &str,
    ) -> Result<(), JsError> {
        if !matches!(event_type, "load" | "error") {
            return Err(JsError::Type(
                "image resource events must be load or error".into(),
            ));
        }

        let is_image = self.document().get(target).is_some_and(|node| {
            node.element().is_some_and(|element| {
                element.namespace == ElementNamespace::Html
                    && element.tag_name.eq_ignore_ascii_case("img")
            })
        });

        if !is_image {
            return Err(JsError::Type(
                "image resource event target must be an image element".into(),
            ));
        }

        self.dispatch_event_with_data(
            target,
            event_type,
            EventDispatchOptions {
                bubbles: false,
                cancelable: false,
                keyboard: None,
                mouse: None,
                require_connected: false,
            },
        )
        .map(|_| ())
    }

    /// Dispatch an event from trusted host input through normal DOM
    /// capture, target, and bubbling listeners.
    ///
    /// Returns false when a listener calls preventDefault().
    pub fn dispatch_event(
        &mut self,
        target: NodeId,
        event_type: &str,
        bubbles: bool,
        cancelable: bool,
    ) -> Result<bool, JsError> {
        self.dispatch_event_with_data(
            target,
            event_type,
            EventDispatchOptions {
                bubbles,
                cancelable,
                keyboard: None,
                mouse: None,
                require_connected: true,
            },
        )
    }

    /// Dispatch a trusted keyboard event with keyboard-specific properties.
    ///
    /// Keyboard events bubble and are cancelable. Returns false when a
    /// listener calls preventDefault().
    pub fn dispatch_keyboard_event(
        &mut self,
        target: NodeId,
        event_type: &str,
        keyboard: KeyboardEventData,
    ) -> Result<bool, JsError> {
        if !matches!(event_type, "keydown" | "keyup") {
            return Err(JsError::Type(
                "dispatch_keyboard_event supports keydown and keyup".into(),
            ));
        }

        self.dispatch_event_with_data(
            target,
            event_type,
            EventDispatchOptions {
                bubbles: true,
                cancelable: true,
                keyboard: Some(keyboard),
                mouse: None,
                require_connected: true,
            },
        )
    }

    /// Dispatch a trusted mouse event with mouse-specific properties.
    ///
    /// Mouse events bubble and are cancelable. Returns false when a
    /// listener calls preventDefault().
    pub fn dispatch_mouse_event(
        &mut self,
        target: NodeId,
        event_type: &str,
        mouse: MouseEventData,
    ) -> Result<bool, JsError> {
        if !matches!(
            event_type,
            "mousedown"
                | "mouseup"
                | "mousemove"
                | "click"
                | "auxclick"
                | "dblclick"
                | "contextmenu"
        ) {
            return Err(JsError::Type(
                "dispatch_mouse_event requires a supported mouse event type".into(),
            ));
        }

        self.dispatch_event_with_data(
            target,
            event_type,
            EventDispatchOptions {
                bubbles: true,
                cancelable: true,
                keyboard: None,
                mouse: Some(mouse),
                require_connected: true,
            },
        )
    }

    fn dispatch_event_with_data(
        &mut self,
        target: NodeId,
        event_type: &str,
        options: EventDispatchOptions,
    ) -> Result<bool, JsError> {
        let EventDispatchOptions {
            bubbles,
            cancelable,
            keyboard,
            mouse,
            require_connected,
        } = options;
        if event_type.is_empty() {
            return Err(JsError::Type(
                "dispatch_event requires a non-empty event type".into(),
            ));
        }

        let valid_target = {
            let document = self.document();
            document.get(target).is_some() && (!require_connected || document.is_connected(target))
        };

        if !valid_target {
            let message = if require_connected {
                "dispatch_event requires a connected event target"
            } else {
                "dispatch_event requires an existing event target"
            };
            return Err(JsError::Type(message.into()));
        }

        let environment = Rc::clone(&self.environment);
        let events = Rc::clone(&self._events);
        let event_type = event_type.to_owned();

        // Dispatch through a context-aware native callback so event
        // listeners share the runtime's normal instruction and call limits.
        let callback = JsValue::native_function_with_context(
            "dispatch_host_event",
            move |_arguments, context| {
                let state = Rc::new(RefCell::new(DomEventState {
                    event_type: event_type.clone(),
                    bubbles,
                    cancelable,
                    default_prevented: false,
                    keyboard: keyboard.clone(),
                    mouse,
                    detail: None,
                    initialized: true,
                    dispatching: false,
                    target: None,
                    current_target: None,
                    event_phase: 0,
                    stop_propagation: false,
                    stop_immediate: false,
                }));

                let event_value = JsValue::HostObject(Rc::new(DomEvent {
                    environment: Rc::clone(&environment),
                    state: Rc::clone(&state),
                    prototype_override: RefCell::new(None),
                    properties: RefCell::new(HashMap::new()),
                    non_enumerable: RefCell::new(HashSet::new()),
                }));

                dispatch_dom_event(&environment, &events, target, state, &event_value, context)
            },
        );

        match self.runtime.call_value(callback, Vec::new())? {
            JsValue::Boolean(not_canceled) => Ok(not_canceled),
            _ => Err(JsError::Type(
                "DOM event dispatcher returned an invalid result".into(),
            )),
        }
    }

    /// Borrow the document for inspection by trusted Rust code.
    pub fn document(&self) -> Ref<'_, Document> {
        self.environment.document.borrow()
    }

    /// Mutably borrow the document for trusted Rust-side operations.
    pub fn document_mut(&self) -> RefMut<'_, Document> {
        self.environment.document.borrow_mut()
    }
}

impl KatzEngine {
    pub fn new() -> Self {
        Self
    }

    /// Create an isolated JavaScript runtime with no browser or host capabilities.
    pub fn new_js_runtime(&self) -> JsRuntime {
        JsRuntime::new()
    }

    /// Parse HTML using Katz's own HTML and DOM implementations.
    pub fn parse_html(&self, source: &str) -> Document {
        katz_html::parse(source)
    }

    /// Create a new DOM-backed runtime with an initially empty document.
    pub fn new_dom_runtime(&self) -> Result<KatzDomRuntime, JsError> {
        self.dom_runtime(Document::new(), true, None, None, None)
    }

    /// Create a DOM-backed runtime with a trusted external script loader.
    pub fn new_dom_runtime_with_resource_loader(
        &self,
        base_url: Option<String>,
        loader: Rc<dyn ScriptResourceLoader>,
    ) -> Result<KatzDomRuntime, JsError> {
        self.dom_runtime(Document::new(), true, base_url, Some(loader), None)
    }

    /// Parse HTML and expose the document to a JavaScript runtime.
    ///
    /// Supported inline classic scripts execute when the parser reaches their
    /// closing tags. Their DOM mutations affect subsequent tree construction.
    pub fn parse_html_runtime(&self, source: &str) -> Result<KatzDomRuntime, JsError> {
        self.parse_html_runtime_with_scripting(source, true)
    }

    /// Parse HTML with an explicit scripting setting.
    pub fn parse_html_runtime_with_scripting(
        &self,
        source: &str,
        scripting_enabled: bool,
    ) -> Result<KatzDomRuntime, JsError> {
        self.parse_html_runtime_configured(source, scripting_enabled, None, None)
    }

    /// Parse HTML with a trusted external script resource loader.
    ///
    /// The loader receives external script requests with the supplied base URL.
    pub fn parse_html_runtime_with_resource_loader(
        &self,
        source: &str,
        base_url: Option<String>,
        loader: Rc<dyn ScriptResourceLoader>,
    ) -> Result<KatzDomRuntime, JsError> {
        self.parse_html_runtime_configured(source, true, base_url, Some(loader))
    }

    /// Parse HTML with explicit scripting and external resource loading settings.
    pub fn parse_html_runtime_with_scripting_and_resource_loader(
        &self,
        source: &str,
        scripting_enabled: bool,
        base_url: Option<String>,
        loader: Rc<dyn ScriptResourceLoader>,
    ) -> Result<KatzDomRuntime, JsError> {
        self.parse_html_runtime_configured(source, scripting_enabled, base_url, Some(loader))
    }

    /// Parse HTML with a host-provided computed CSS resolver.
    pub fn parse_html_runtime_with_computed_style_resolver(
        &self,
        source: &str,
        resolver: Rc<dyn ComputedStyleResolver>,
    ) -> Result<KatzDomRuntime, JsError> {
        self.parse_html_runtime_configured_with_resolver(source, true, None, None, Some(resolver))
    }

    /// Parse HTML with resource loading and computed CSS available to parser scripts.
    pub fn parse_html_runtime_with_resource_loader_and_computed_style_resolver(
        &self,
        source: &str,
        base_url: Option<String>,
        loader: Rc<dyn ScriptResourceLoader>,
        resolver: Rc<dyn ComputedStyleResolver>,
    ) -> Result<KatzDomRuntime, JsError> {
        self.parse_html_runtime_configured_with_resolver(
            source,
            true,
            base_url,
            Some(loader),
            Some(resolver),
        )
    }

    fn parse_html_runtime_configured(
        &self,
        source: &str,
        scripting_enabled: bool,
        base_url: Option<String>,
        loader: Option<Rc<dyn ScriptResourceLoader>>,
    ) -> Result<KatzDomRuntime, JsError> {
        self.parse_html_runtime_configured_with_resolver(
            source,
            scripting_enabled,
            base_url,
            loader,
            None,
        )
    }

    fn parse_html_runtime_configured_with_resolver(
        &self,
        source: &str,
        scripting_enabled: bool,
        base_url: Option<String>,
        loader: Option<Rc<dyn ScriptResourceLoader>>,
        computed_style_resolver: Option<Rc<dyn ComputedStyleResolver>>,
    ) -> Result<KatzDomRuntime, JsError> {
        let browser = RefCell::new(self.dom_runtime(
            Document::new(),
            scripting_enabled,
            base_url,
            loader,
            computed_style_resolver,
        )?);
        let script_report = RefCell::new(ScriptExecutionReport::default());

        let (parsed_document, parser_input) =
            katz_html::parse_with_scripting_and_parser_handler_with_input_and_checkpoint(
                source,
                scripting_enabled,
                |parser_document, script_id, parser_input| {
                    let mut browser = browser.borrow_mut();
                    let mut report = script_report.borrow_mut();
                    browser.execute_parser_inline_script(
                        parser_document,
                        script_id,
                        parser_input,
                        &mut report,
                    );
                },
                |parser_document, _| {
                    let mut browser = browser.borrow_mut();
                    let mut report = script_report.borrow_mut();
                    browser.drain_parser_resource_completions(
                        Some(parser_document),
                        &mut report,
                        false,
                    );
                },
            );

        let mut browser = browser.into_inner();
        let mut script_report = script_report.into_inner();

        // An EOF-terminated parser script is already started even though it
        // never received an end tag and therefore never ran.
        for script_id in parser_input.unclosed_script_ids() {
            browser
                .environment
                .attempted_scripts
                .borrow_mut()
                .insert(script_id);
        }

        *browser.environment.document.borrow_mut() = parsed_document;

        // Deferred scripts wait for their resources, then execute in
        // encounter order. Async completions continue to run while waiting.
        browser.finish_deferred_scripts(&mut script_report);

        browser.parser_script_report = Some(script_report);

        Ok(browser)
    }

    fn dom_runtime(
        &self,
        document: Document,
        scripting_enabled: bool,
        document_base_url: Option<String>,
        script_resource_loader: Option<Rc<dyn ScriptResourceLoader>>,
        computed_style_resolver: Option<Rc<dyn ComputedStyleResolver>>,
    ) -> Result<KatzDomRuntime, JsError> {
        let root = document.root();
        let (resource_completion_sender, resource_completion_receiver) = mpsc::channel();
        let events = Rc::new(EventRegistry {
            listeners: RefCell::new(HashMap::new()),
            event_handlers: RefCell::new(HashMap::new()),
            next_listener_id: Cell::new(1),
        });
        let environment = Rc::new(DomEnvironment {
            document: RefCell::new(document),
            nodes: RefCell::new(HashMap::new()),
            collections: RefCell::new(HashMap::new()),
            image_intrinsic_sizes: RefCell::new(HashMap::new()),
            canvas_contexts: RefCell::new(HashMap::new()),
            mutation_observers: RefCell::new(Vec::new()),
            interface_prototypes: RefCell::new(DomInterfacePrototypes::default()),
            events: Rc::downgrade(&events),
            parser_input: RefCell::new(None),
            attempted_scripts: RefCell::new(HashSet::new()),
            dynamic_script_report: RefCell::new(ScriptExecutionReport::default()),
            script_source_diagnostics: RefCell::new(Vec::new()),
            deferred_scripts: RefCell::new(Vec::new()),
            resource_completion_sender,
            resource_completion_receiver: RefCell::new(resource_completion_receiver),
            scripting_enabled,
            document_base_url,
            script_resource_loader,
            computed_style_resolver,
            import_map: RefCell::new(ImportMap::default()),
            resolved_module_set: Rc::new(RefCell::new(HashSet::new())),
        });

        let document_value = wrap_node(&environment, root)?;
        let JsValue::HostObject(document_host) = document_value else {
            return Err(JsError::Type(
                "Failed to create document host object".into(),
            ));
        };

        let navigator_host: Rc<dyn HostObject> = Rc::new(NavigatorHost);
        let location_host: Rc<dyn HostObject> =
            Rc::new(LocationHost::new(environment.document_base_url.as_deref()));
        let window_host: Rc<WindowHost> = Rc::new_cyclic(|self_reference| WindowHost {
            self_reference: self_reference.clone(),
            document: document_host.clone(),
            navigator: navigator_host.clone(),
            location: location_host.clone(),
            environment: environment.clone(),
            events: Rc::downgrade(&events),
            target: root,
            properties: RefCell::new(HashMap::new()),
            accessors: RefCell::new(HashMap::new()),
            non_enumerable: RefCell::new(HashSet::new()),
        });

        let mut runtime = JsRuntime::new().with_instruction_limit(2_000_000);

        let dom_exception_prototype = Rc::new(RefCell::new(None::<JsValue>));
        let constructor_prototype = dom_exception_prototype.clone();

        runtime.register_native_constructor("DOMException", move |arguments| {
            let argument_string = |index: usize, default: &str| match arguments.get(index) {
                None | Some(JsValue::Undefined) => default.to_owned(),
                Some(value) => value.to_js_string(),
            };

            let prototype = constructor_prototype
                .try_borrow()
                .map_err(|_| JsError::Type("DOMException prototype is already borrowed".into()))?
                .clone()
                .ok_or_else(|| JsError::Type("DOMException prototype is unavailable".into()))?;

            Ok(JsValue::HostObject(Rc::new(DomExceptionHost {
                message: argument_string(0, ""),
                name: argument_string(1, "Error"),
                prototype,
            })))
        })?;

        let prototype = runtime.evaluate("DOMException.prototype")?;
        *dom_exception_prototype
            .try_borrow_mut()
            .map_err(|_| JsError::Type("DOMException prototype is already borrowed".into()))? =
            Some(prototype);

        runtime.evaluate("Object.setPrototypeOf(DOMException.prototype, Error.prototype)")?;

        let observer_environment = Rc::downgrade(&environment);
        runtime.register_native_constructor("MutationObserver", move |arguments| {
            let callback = arguments
                .first()
                .cloned()
                .ok_or_else(|| JsError::Type("MutationObserver requires a callback".into()))?;

            if !matches!(callback, JsValue::Function(_) | JsValue::NativeFunction(_)) {
                return Err(JsError::Type(
                    "MutationObserver callback must be callable".into(),
                ));
            }

            let environment = observer_environment
                .upgrade()
                .ok_or_else(|| JsError::Type("MutationObserver document is unavailable".into()))?;

            let mut registered = environment
                .mutation_observers
                .try_borrow_mut()
                .map_err(|_| {
                    JsError::Type("MutationObserver registry is already borrowed".into())
                })?;
            registered.retain(|observer| observer.upgrade().is_some());

            if registered.len() >= MAX_MUTATION_OBSERVERS {
                return Err(JsError::LimitExceeded("MutationObserver instances"));
            }

            let observer = Rc::new(MutationObserverHost {
                environment: Rc::downgrade(&environment),
                state: Rc::new(RefCell::new(MutationObserverState {
                    callback,
                    observations: Vec::new(),
                    records: Vec::new(),
                })),
                prototype_override: RefCell::new(None),
            });

            registered.push(Rc::downgrade(&observer));
            let host: Rc<dyn HostObject> = observer;
            Ok(JsValue::HostObject(host))
        })?;
        let timer_queue = Rc::new(RefCell::new(DomTimerQueue {
            time_origin: Some(Instant::now()),
            ..DomTimerQueue::default()
        }));

        let message_channel_prototype_slot = Rc::new(RefCell::new(None::<JsValue>));
        let constructor_prototype_slot = message_channel_prototype_slot.clone();
        let channel_scheduler = timer_queue.clone();
        let channel_environment = Rc::downgrade(&environment);

        runtime.register_native_constructor("MessageChannel", move |_arguments| {
            let prototype = constructor_prototype_slot
                .try_borrow()
                .map_err(|_| JsError::Type("MessageChannel prototype is already borrowed".into()))?
                .clone()
                .ok_or_else(|| JsError::Type("MessageChannel prototype is unavailable".into()))?;

            let environment = channel_environment
                .upgrade()
                .ok_or_else(|| JsError::Type("DOM environment is unavailable".into()))?;

            Ok(create_message_channel(
                channel_scheduler.clone(),
                &environment,
                prototype,
            ))
        })?;

        let message_channel_prototype = runtime.evaluate("MessageChannel.prototype")?;
        *message_channel_prototype_slot
            .try_borrow_mut()
            .map_err(|_| JsError::Type("MessageChannel prototype is already borrowed".into()))? =
            Some(message_channel_prototype);

        for (name, repeating) in [("setTimeout", false), ("setInterval", true)] {
            let timer_queue = timer_queue.clone();
            runtime.register_native_function(name, move |arguments| {
                schedule_dom_timer(&timer_queue, arguments, repeating, false)
            })?;
        }

        let animation_timer_queue = timer_queue.clone();
        runtime.register_native_function("requestAnimationFrame", move |arguments| {
            schedule_dom_timer(&animation_timer_queue, arguments, false, true)
        })?;

        for name in ["clearTimeout", "clearInterval", "cancelAnimationFrame"] {
            let timer_queue = timer_queue.clone();
            runtime.register_native_function(name, move |arguments| {
                clear_dom_timer(&timer_queue, arguments)
            })?;
        }

        let computed_style_environment = Rc::downgrade(&environment);
        let computed_style_resolver = environment.computed_style_resolver.clone();

        runtime.register_native_function("getComputedStyle", move |arguments| {
            let environment = computed_style_environment
                .upgrade()
                .ok_or_else(|| JsError::Type("DOM environment is unavailable".into()))?;

            let host = match arguments.first() {
                Some(JsValue::HostObject(host)) => host.clone(),
                _ => {
                    return Err(JsError::Type(
                        "getComputedStyle requires an Element argument".into(),
                    ));
                }
            };

            let element = host
                .as_any()
                .downcast_ref::<DomNode>()
                .ok_or_else(|| JsError::Type("getComputedStyle requires a DOM Element".into()))?;

            if !Rc::ptr_eq(&element.environment, &environment) {
                return Err(JsError::Type(
                    "getComputedStyle received an element from another document".into(),
                ));
            }

            let node_id = element.id;
            let is_element = {
                let document = borrow_document(&environment)?;
                document
                    .get(node_id)
                    .is_some_and(|node| matches!(node.kind(), NodeKind::Element(_)))
            };

            if !is_element {
                return Err(JsError::Type(
                    "getComputedStyle requires an Element argument".into(),
                ));
            }

            Ok(JsValue::HostObject(Rc::new(DomComputedStyleDeclaration {
                environment: Rc::downgrade(&environment),
                node_id,
                resolver: computed_style_resolver.clone(),
            })))
        })?;

        let image_environment = environment.clone();

        runtime.register_native_constructor("Image", move |arguments| {
            let mut document = borrow_document_mut(&image_environment)?;
            let id = document.create_element("img".to_owned(), Vec::new());

            for (index, attribute) in ["width", "height"].into_iter().enumerate() {
                if let Some(value) = arguments.get(index) {
                    document
                        .set_attribute(id, attribute, value.to_js_string())
                        .map_err(dom_error)?;
                }
            }

            drop(document);
            wrap_node(&image_environment, id)
        })?;

        for interface_name in [
            "EventTarget",
            "Node",
            "Document",
            "DocumentFragment",
            "DocumentType",
            "CharacterData",
            "Text",
            "Comment",
            "CDATASection",
            "ProcessingInstruction",
            "Element",
            "SVGElement",
            "HTMLElement",
            "HTMLImageElement",
            "Window",
            "ShadowRoot",
        ] {
            let constructor_name = interface_name.to_owned();
            runtime.register_native_constructor(interface_name, move |_arguments| {
                Err(JsError::Type(format!(
                    "Illegal constructor: {constructor_name}"
                )))
            })?;
        }

        let event_environment = environment.clone();
        runtime.register_native_constructor("Event", move |arguments| {
            let event_type = arguments
                .first()
                .map(JsValue::to_js_string)
                .unwrap_or_default();
            let option_is_truthy = |name: &str| {
                arguments
                    .get(1)
                    .and_then(|options| options.get_own_property(name))
                    .is_some_and(|value| value.is_truthy())
            };

            let state = DomEventState {
                event_type,
                bubbles: option_is_truthy("bubbles"),
                cancelable: option_is_truthy("cancelable"),
                default_prevented: false,
                keyboard: None,
                mouse: None,
                detail: None,
                initialized: true,
                dispatching: false,
                target: None,
                current_target: None,
                event_phase: 0,
                stop_propagation: false,
                stop_immediate: false,
            };

            Ok(JsValue::HostObject(Rc::new(DomEvent {
                environment: event_environment.clone(),
                state: Rc::new(RefCell::new(state)),
                prototype_override: RefCell::new(None),
                properties: RefCell::new(HashMap::new()),
                non_enumerable: RefCell::new(HashSet::new()),
            })))
        })?;

        let mouse_event_environment = environment.clone();
        runtime.register_native_constructor("MouseEvent", move |arguments| {
            let event_type = arguments
                .first()
                .map(JsValue::to_js_string)
                .unwrap_or_default();

            let number = |name: &str| {
                arguments
                    .get(1)
                    .and_then(|options| options.get_own_property(name))
                    .map(|value| value.to_number())
                    .unwrap_or(0.0)
            };
            let flag = |name: &str| {
                arguments
                    .get(1)
                    .and_then(|options| options.get_own_property(name))
                    .is_some_and(|value| value.is_truthy())
            };

            let state = DomEventState {
                event_type,
                bubbles: flag("bubbles"),
                cancelable: flag("cancelable"),
                default_prevented: false,
                keyboard: None,
                mouse: Some(MouseEventData {
                    client_x: number("clientX"),
                    client_y: number("clientY"),
                    button: number("button") as i16,
                    buttons: number("buttons") as u16,
                    shift_key: flag("shiftKey"),
                    ctrl_key: flag("ctrlKey"),
                    alt_key: flag("altKey"),
                    meta_key: flag("metaKey"),
                }),
                detail: None,
                initialized: true,
                dispatching: false,
                target: None,
                current_target: None,
                event_phase: 0,
                stop_propagation: false,
                stop_immediate: false,
            };

            Ok(JsValue::HostObject(Rc::new(DomEvent {
                environment: mouse_event_environment.clone(),
                state: Rc::new(RefCell::new(state)),
                prototype_override: RefCell::new(None),
                properties: RefCell::new(HashMap::new()),
                non_enumerable: RefCell::new(HashSet::new()),
            })))
        })?;

        runtime.evaluate(
            r#"
            Object.setPrototypeOf(Node.prototype, EventTarget.prototype);
            Object.setPrototypeOf(Window.prototype, EventTarget.prototype);

            Object.defineProperty(EventTarget.prototype, "addEventListener", {
                configurable: true,
                enumerable: false,
                writable: true,
                value: function(type, callback, options) {
                    return this.addEventListener(type, callback, options);
                }
            });
            Object.defineProperty(EventTarget.prototype, "removeEventListener", {
                configurable: true,
                enumerable: false,
                writable: true,
                value: function(type, callback, options) {
                    return this.removeEventListener(type, callback, options);
                }
            });
            Object.defineProperty(EventTarget.prototype, "dispatchEvent", {
                configurable: true,
                enumerable: false,
                writable: true,
                value: function(event) {
                    return this.dispatchEvent(event);
                }
            });
            Object.setPrototypeOf(Document.prototype, Node.prototype);
            Object.setPrototypeOf(DocumentFragment.prototype, Node.prototype);
            Object.setPrototypeOf(DocumentType.prototype, Node.prototype);
            Object.setPrototypeOf(CharacterData.prototype, Node.prototype);
            Object.setPrototypeOf(Text.prototype, CharacterData.prototype);
            Object.setPrototypeOf(Comment.prototype, CharacterData.prototype);
            Object.setPrototypeOf(CDATASection.prototype, CharacterData.prototype);
            Object.setPrototypeOf(ProcessingInstruction.prototype, CharacterData.prototype);
            Object.setPrototypeOf(Element.prototype, Node.prototype);
            Object.setPrototypeOf(SVGElement.prototype, Element.prototype);
            Object.setPrototypeOf(HTMLElement.prototype, Element.prototype);
            Object.setPrototypeOf(HTMLImageElement.prototype, HTMLElement.prototype);
            Object.setPrototypeOf(Image.prototype, HTMLImageElement.prototype);
            Object.setPrototypeOf(ShadowRoot.prototype, DocumentFragment.prototype);
            Object.setPrototypeOf(MouseEvent.prototype, Event.prototype);
            Event.prototype.preventDefault = function() {};
            Event.prototype.stopPropagation = function() {};
            Event.prototype.stopImmediatePropagation = function() {};
            "#,
        )?;

        let prototype_for = |name: &str| {
            runtime
                .get_global(name)
                .and_then(|constructor| constructor.get_own_property("prototype"))
        };

        {
            let mut prototypes = environment
                .interface_prototypes
                .try_borrow_mut()
                .map_err(|_| JsError::Type("DOM prototypes are already borrowed".into()))?;
            prototypes.event_target = prototype_for("EventTarget");
            prototypes.window = prototype_for("Window");
            prototypes.node = prototype_for("Node");
            prototypes.document = prototype_for("Document");
            prototypes.document_fragment = prototype_for("DocumentFragment");
            prototypes.document_type = prototype_for("DocumentType");
            prototypes.character_data = prototype_for("CharacterData");
            prototypes.text = prototype_for("Text");
            prototypes.comment = prototype_for("Comment");
            prototypes.processing_instruction = prototype_for("ProcessingInstruction");
            prototypes.svg_element = prototype_for("SVGElement");
            prototypes.element = prototype_for("Element");
            prototypes.html_element = prototype_for("HTMLElement");
            prototypes.html_image_element = prototype_for("HTMLImageElement");
            prototypes.image = prototype_for("Image");
            prototypes.event = prototype_for("Event");
            prototypes.mouse_event = prototype_for("MouseEvent");
        }

        for name in [
            "Image",
            "RegExp",
            "Event",
            "MouseEvent",
            "EventTarget",
            "Node",
            "Document",
            "DocumentFragment",
            "DocumentType",
            "CharacterData",
            "Text",
            "Comment",
            "CDATASection",
            "ProcessingInstruction",
            "Element",
            "SVGElement",
            "HTMLElement",
            "HTMLImageElement",
            "Window",
            "ShadowRoot",
            "MutationObserver",
            "getComputedStyle",
        ] {
            if let Some(constructor) = runtime.get_global(name) {
                window_host
                    .properties
                    .borrow_mut()
                    .insert(name.to_owned(), constructor);
            }
        }

        let node_filter_host: Rc<dyn HostObject> = Rc::new(NodeFilterHost);
        window_host.properties.borrow_mut().insert(
            "NodeFilter".to_owned(),
            JsValue::HostObject(node_filter_host.clone()),
        );

        let window_host: Rc<dyn HostObject> = window_host;
        runtime.register_global_object(window_host.clone())?;
        runtime.register_host_object("NodeFilter", node_filter_host)?;
        runtime.register_host_object("document", document_host)?;
        runtime.register_host_object("navigator", navigator_host)?;
        runtime.register_host_object("location", location_host)?;
        runtime.register_host_object("window", window_host.clone())?;
        runtime.register_host_object("self", window_host.clone())?;
        runtime.register_host_object("globalThis", window_host)?;

        Ok(KatzDomRuntime {
            runtime,
            environment,
            _events: events,
            timer_queue,
            scripting_enabled,
            parser_script_report: None,
        })
    }
}

fn collect_html_script_nodes(document: &Document) -> Vec<NodeId> {
    let mut scripts = Vec::new();
    let mut pending = document
        .get(document.root())
        .map(|node| node.children().iter().rev().copied().collect::<Vec<_>>())
        .unwrap_or_default();

    while let Some(id) = pending.pop() {
        let Some(node) = document.get(id) else {
            continue;
        };

        if node.element().is_some_and(|element| {
            element.namespace == ElementNamespace::Html && element.tag_name == "script"
        }) {
            scripts.push(id);
            continue;
        }

        // Template contents are stored in a separate fragment and are not
        // ordinary children, so scripts inside templates are not discovered.
        pending.extend(node.children().iter().rev().copied());
    }

    scripts
}

#[derive(Debug)]
struct DeferredScript {
    script_index: usize,
    module: bool,
    fetch_options: ScriptResourceFetchOptions,
    result: Option<Result<ScriptResourceResponse, JsError>>,
}

struct ScriptElementData {
    connected: bool,
    src: Option<String>,
    integrity: Option<String>,
    crossorigin: Option<String>,
    classic_type: bool,
    module_type: bool,
    import_map_type: bool,
    async_attribute: bool,
    defer_attribute: bool,
    inline_source: String,
}

fn inline_script_data(document: &Document, id: NodeId) -> Result<ScriptElementData, JsError> {
    let node = document
        .get(id)
        .ok_or_else(|| JsError::Type("Invalid script element".into()))?;

    let element = node
        .element()
        .filter(|element| {
            element.namespace == ElementNamespace::Html && element.tag_name == "script"
        })
        .ok_or_else(|| JsError::Type("Expected an HTML script element".into()))?;

    let connected = node_is_connected(document, id);
    let src = element
        .attributes
        .iter()
        .find(|attribute| attribute.name == "src")
        .map(|attribute| attribute.value.clone());
    let integrity = element
        .attributes
        .iter()
        .find(|attribute| attribute.name == "integrity")
        .map(|attribute| attribute.value.clone());
    let crossorigin = element
        .attributes
        .iter()
        .find(|attribute| attribute.name == "crossorigin")
        .map(|attribute| attribute.value.clone());
    let script_type = element
        .attributes
        .iter()
        .find(|attribute| attribute.name == "type")
        .map(|attribute| attribute.value.as_str());
    let classic_type = is_classic_javascript_type(script_type);
    let module_type = is_module_script_type(script_type);
    let import_map_type = is_import_map_script_type(script_type);
    let async_attribute = element
        .attributes
        .iter()
        .any(|attribute| attribute.name == "async");
    let defer_attribute = element
        .attributes
        .iter()
        .any(|attribute| attribute.name == "defer");
    let inline_source = script_text_content(document, id)?;

    Ok(ScriptElementData {
        connected,
        src,
        integrity,
        crossorigin,
        classic_type,
        module_type,
        import_map_type,
        async_attribute,
        defer_attribute,
        inline_source,
    })
}

fn script_resource_fetch_options(
    crossorigin: Option<&str>,
    is_module: bool,
) -> ScriptResourceFetchOptions {
    let mode = if is_module || crossorigin.is_some() {
        ScriptResourceRequestMode::Cors
    } else {
        ScriptResourceRequestMode::NoCors
    };

    let credentials_mode = if crossorigin
        .is_some_and(|value| value.eq_ignore_ascii_case("use-credentials"))
        || (!is_module && crossorigin.is_none())
    {
        ScriptResourceCredentialsMode::Include
    } else {
        ScriptResourceCredentialsMode::SameOrigin
    };

    ScriptResourceFetchOptions {
        mode,
        credentials_mode,
    }
}

fn serialized_document_origin(document_url: Option<&str>) -> String {
    document_url
        .and_then(|value| Url::parse(value).ok())
        .map(|url| url.origin().ascii_serialization())
        .unwrap_or_else(|| "null".to_owned())
}

fn load_external_script_source(
    environment: &Rc<DomEnvironment>,
    src: &str,
    integrity: Option<&str>,
    effective_base_url: Option<&str>,
    fetch_options: ScriptResourceFetchOptions,
) -> Result<String, JsError> {
    let loader = environment
        .script_resource_loader
        .as_ref()
        .ok_or_else(|| JsError::Type("No external script resource loader is configured".into()))?;

    let needs_resolved_url =
        has_sri_metadata(integrity) || fetch_options.mode == ScriptResourceRequestMode::Cors;

    let request_base_url = match effective_base_url {
        Some(value) => Some(value.to_owned()),
        None if needs_resolved_url => {
            let document = borrow_document(environment)?;
            Some(effective_document_base_url(
                &document,
                environment.document_base_url.as_deref(),
            )?)
        }
        None => environment.document_base_url.clone(),
    };

    let requested_url = if needs_resolved_url {
        Some(resolve_external_module_url(
            src,
            request_base_url.as_deref(),
        )?)
    } else {
        None
    };

    let request = ScriptResourceRequest {
        src: src.to_owned(),
        origin: serialized_document_origin(environment.document_base_url.as_deref()),
        base_url: request_base_url,
        max_bytes: MAX_SCRIPT_RESOURCE_BYTES,
    };

    let fetched = loader
        .load_with_options(&request, &fetch_options)
        .map_err(script_resource_error_to_js_error)?;

    let cors_validated = fetched.cors_validated;
    let response = validate_external_script_response(fetched.response, request.max_bytes)?;

    verify_script_resource_response(
        &response,
        &fetch_options,
        cors_validated,
        requested_url.as_deref(),
        environment.document_base_url.as_deref(),
        integrity,
    )?;

    Ok(response.body)
}

fn validate_external_script_response(
    response: ScriptResourceResponse,
    max_bytes: usize,
) -> Result<ScriptResourceResponse, JsError> {
    validate_external_script_response_metadata(&response, max_bytes)?;
    Ok(response)
}

fn validate_external_script_response_metadata(
    response: &ScriptResourceResponse,
    max_bytes: usize,
) -> Result<(), JsError> {
    if response.body.len() > max_bytes {
        return Err(JsError::Type(format!(
            "External script response exceeds the {max_bytes}-byte limit"
        )));
    }

    let mime_essence = response.content_type.split(';').next().unwrap_or("").trim();

    if mime_essence.is_empty() || !is_classic_javascript_type(Some(mime_essence)) {
        return Err(JsError::Type(format!(
            "Unsupported external script MIME type: {}",
            response.content_type
        )));
    }

    Ok(())
}

fn has_sri_metadata(metadata: Option<&str>) -> bool {
    metadata.is_some_and(|value| !parse_sri_metadata(value).is_empty())
}

fn same_origin_urls(left: &str, right: &str) -> bool {
    match (Url::parse(left), Url::parse(right)) {
        (Ok(left), Ok(right)) => left.origin() == right.origin(),
        _ => false,
    }
}

fn verify_script_resource_response(
    response: &ScriptResourceResponse,
    fetch_options: &ScriptResourceFetchOptions,
    cors_validated: bool,
    requested_url: Option<&str>,
    document_url: Option<&str>,
    integrity: Option<&str>,
) -> Result<(), JsError> {
    let has_integrity = has_sri_metadata(integrity);

    let Some(requested_url) = requested_url else {
        if has_integrity {
            return Err(JsError::Type(
                "Unable to resolve the URL of an integrity-protected script".into(),
            ));
        }
        return Ok(());
    };

    // An unknown document origin is treated as cross-origin.
    let document_url = document_url.unwrap_or(INLINE_MODULE_FALLBACK_URL);
    let response_url = response.final_url.as_deref().unwrap_or(requested_url);

    let cross_origin = !same_origin_urls(requested_url, document_url)
        || !same_origin_urls(response_url, document_url);

    if cross_origin {
        if fetch_options.mode != ScriptResourceRequestMode::Cors {
            if has_integrity {
                return Err(JsError::Type(
                    "Cross-origin subresource integrity requires CORS mode".into(),
                ));
            }
            // Ordinary classic scripts without crossorigin retain no-CORS behavior.
            return Ok(());
        }

        if !cors_validated {
            return Err(JsError::Type(
                "Cross-origin script response failed CORS validation".into(),
            ));
        }
    }

    if let Some(metadata) = integrity {
        if has_integrity && !verify_integrity_metadata(response.body.as_bytes(), metadata) {
            return Err(JsError::Type(format!(
                "Subresource integrity check failed for script '{requested_url}'"
            )));
        }
    }

    Ok(())
}

fn validate_external_module_response_metadata(
    response: &ScriptResourceResponse,
    max_bytes: usize,
) -> Result<(), JsError> {
    if response.body.len() > max_bytes {
        return Err(JsError::Type(format!(
            "External module response exceeds the {max_bytes}-byte limit"
        )));
    }

    let mime_essence = response.content_type.split(';').next().unwrap_or("").trim();

    if mime_essence.is_empty() || !is_classic_javascript_type(Some(mime_essence)) {
        return Err(JsError::Type(format!(
            "Unsupported external module MIME type: {}",
            response.content_type
        )));
    }

    Ok(())
}

const INLINE_MODULE_FALLBACK_URL: &str = "katz-inline://document/inline-module.js";

/// Compute the current document base URL from the first HTML <base href>
/// element in tree order, falling back to the configured document URL.
fn effective_document_base_url(
    document: &Document,
    fallback_base_url: Option<&str>,
) -> Result<String, JsError> {
    let fallback = match fallback_base_url {
        Some(value) => Url::parse(value)
            .map_err(|error| JsError::Type(format!("Invalid document base URL: {error}")))?,
        None => {
            Url::parse(INLINE_MODULE_FALLBACK_URL).expect("static inline fallback URL is valid")
        }
    };

    let mut pending = document
        .get(document.root())
        .map(|node| node.children().iter().rev().copied().collect::<Vec<_>>())
        .unwrap_or_default();

    while let Some(id) = pending.pop() {
        let node = document.get(id).ok_or_else(|| {
            JsError::Type("Invalid document child while resolving base URL".into())
        })?;

        if let Some(element) = node.element() {
            if element.namespace == ElementNamespace::Html && element.tag_name == "base" {
                if let Some(href) = element
                    .attributes
                    .iter()
                    .find(|attribute| attribute.name == "href")
                {
                    let resolved = fallback
                        .join(href.value.trim())
                        .unwrap_or_else(|_| fallback.clone());

                    if matches!(resolved.scheme(), "data" | "javascript") {
                        return Ok(fallback.to_string());
                    }

                    return Ok(resolved.to_string());
                }
            }
        }

        pending.extend(node.children().iter().rev().copied());
    }

    Ok(fallback.to_string())
}

/// Resolve an external script URL for use as its module graph identity.
/// The resource loader still receives the original `src` and base URL.
fn resolve_external_module_url(src: &str, base_url: Option<&str>) -> Result<String, JsError> {
    if let Ok(absolute) = Url::parse(src) {
        return Ok(absolute.to_string());
    }

    let base = match base_url {
        Some(value) => Url::parse(value)
            .map_err(|error| JsError::Type(format!("Invalid document base URL: {error}")))?,
        None => Url::parse("katz-inline://document/").expect("static fallback URL is valid"),
    };

    base.join(src)
        .map(|url| url.to_string())
        .map_err(|error| JsError::Type(format!("Invalid module script URL: {error}")))
}

fn canonicalize_absolute_module_url(value: &str) -> Result<String, JsError> {
    Url::parse(value)
        .map(|url| url.to_string())
        .map_err(|error| JsError::Type(format!("Invalid canonical module URL: {error}")))
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct SpecifierResolutionRecord {
    serialized_base_url: String,
    specifier: String,
    specifier_as_url: Option<String>,
}

fn is_special_url(value: &str) -> bool {
    Url::parse(value).is_ok_and(|url| {
        matches!(
            url.scheme(),
            "ftp" | "file" | "http" | "https" | "ws" | "wss"
        )
    })
}

fn scope_matches_referrer(scope: &str, referrer: &str) -> bool {
    scope == referrer || (scope.ends_with('/') && referrer.starts_with(scope))
}

fn scope_entry_matches_record(key: &str, record: &SpecifierResolutionRecord) -> bool {
    key == record.specifier
        || (key.ends_with('/')
            && record.specifier.starts_with(key)
            && record
                .specifier_as_url
                .as_deref()
                .map(is_special_url)
                .unwrap_or(true))
}

#[derive(Clone, Debug, Default)]
struct ImportMap {
    imports: HashMap<String, Option<String>>,
    scopes: HashMap<String, HashMap<String, Option<String>>>,
    integrity: HashMap<String, String>,
}

impl ImportMap {
    fn merge(&mut self, mut other: Self, resolved_module_set: &HashSet<SpecifierResolutionRecord>) {
        // Filter only scope rules that could affect a prior resolution
        // made by a module whose URL matches this scope.
        for (scope, entries) in other.scopes.iter_mut() {
            for record in resolved_module_set {
                if scope_matches_referrer(scope, &record.serialized_base_url) {
                    entries.retain(|key, _| !scope_entry_matches_record(key, record));
                }
            }
        }

        // A new global key beginning with an already-resolved specifier
        // could alter its resolution, so discard that new rule.
        for record in resolved_module_set {
            other
                .imports
                .retain(|key, _| !key.starts_with(&record.specifier));
        }

        // Earlier mappings win when maps contain the same key.
        for (key, value) in other.imports {
            self.imports.entry(key).or_insert(value);
        }

        for (scope, entries) in other.scopes {
            let existing = self.scopes.entry(scope).or_default();
            for (key, value) in entries {
                existing.entry(key).or_insert(value);
            }
        }

        // Integrity entries are keyed by normalized URL. Earlier maps win.
        for (url, metadata) in other.integrity {
            self.integrity.entry(url).or_insert(metadata);
        }
    }
}

fn import_map_base_url(
    environment: &DomEnvironment,
    document: &Document,
) -> Result<String, JsError> {
    effective_document_base_url(document, environment.document_base_url.as_deref())
}

fn resolve_import_map_url(value: &str, base_url: &str) -> Result<String, JsError> {
    let base = Url::parse(base_url)
        .map_err(|error| JsError::Type(format!("Invalid import map base URL: {error}")))?;

    if let Ok(absolute) = Url::parse(value) {
        return Ok(absolute.to_string());
    }

    base.join(value)
        .map(|url| url.to_string())
        .map_err(|error| JsError::Type(format!("Invalid import map URL '{value}': {error}")))
}

fn normalize_import_map_key(key: &str, base_url: &str) -> Option<String> {
    if key.is_empty() {
        return None;
    }

    let is_url_like = Url::parse(key).is_ok()
        || key.starts_with('/')
        || key.starts_with("./")
        || key.starts_with("../");

    if !is_url_like {
        return Some(key.to_owned());
    }

    resolve_url_like_import_map_value(key, base_url)
}

fn resolve_url_like_import_map_value(value: &str, base_url: &str) -> Option<String> {
    if let Ok(absolute) = Url::parse(value) {
        return Some(absolute.to_string());
    }

    if !(value.starts_with('/') || value.starts_with("./") || value.starts_with("../")) {
        return None;
    }

    Url::parse(base_url)
        .ok()?
        .join(value)
        .ok()
        .map(|url| url.to_string())
}

fn parse_import_map_entries(
    value: &JsonValue,
    base_url: &str,
) -> Result<HashMap<String, Option<String>>, JsError> {
    let object = value
        .as_object()
        .ok_or_else(|| JsError::Type("Import map entries must be a JSON object".into()))?;
    let mut entries = HashMap::new();

    for (raw_key, raw_target) in object {
        let Some(key) = normalize_import_map_key(raw_key, base_url) else {
            continue;
        };

        // Invalid targets are retained as blocking entries. This prevents
        // fallback to another prefix or the global map for this key.
        let mut target = match raw_target {
            JsonValue::String(value) => resolve_url_like_import_map_value(value, base_url),
            _ => None,
        };

        if key.ends_with('/') && target.as_deref().is_some_and(|value| !value.ends_with('/')) {
            target = None;
        }

        entries.entry(key).or_insert(target);
    }

    Ok(entries)
}

fn parse_module_integrity_map(
    value: &JsonValue,
    base_url: &str,
) -> Result<HashMap<String, String>, JsError> {
    let object = value
        .as_object()
        .ok_or_else(|| JsError::Type("Import map integrity must be a JSON object".into()))?;
    let mut entries = HashMap::new();

    for (raw_url, raw_metadata) in object {
        // Integrity keys are URLs, not bare module specifiers.
        let Some(url) = resolve_url_like_import_map_value(raw_url, base_url) else {
            continue;
        };
        let Some(metadata) = raw_metadata.as_str() else {
            continue;
        };

        entries.insert(url, metadata.to_owned());
    }

    Ok(entries)
}

fn parse_import_map(source: &str, base_url: &str) -> Result<ImportMap, JsError> {
    let json: JsonValue = serde_json::from_str(source)
        .map_err(|error| JsError::Type(format!("Invalid import map JSON: {error}")))?;
    let object = json
        .as_object()
        .ok_or_else(|| JsError::Type("An import map must be a JSON object".into()))?;

    let imports = match object.get("imports") {
        Some(value) => parse_import_map_entries(value, base_url)?,
        None => HashMap::new(),
    };

    let mut scopes = HashMap::new();
    if let Some(raw_scopes) = object.get("scopes") {
        let raw_scopes = raw_scopes
            .as_object()
            .ok_or_else(|| JsError::Type("Import map scopes must be a JSON object".into()))?;

        for (raw_scope, raw_entries) in raw_scopes {
            if !raw_entries.is_object() {
                return Err(JsError::Type(format!(
                    "Import map scope '{raw_scope}' must contain a JSON object"
                )));
            }

            // Invalid scope URLs are ignored independently.
            let Ok(scope) = resolve_import_map_url(raw_scope, base_url) else {
                continue;
            };

            let entries = parse_import_map_entries(raw_entries, base_url)?;
            scopes.entry(scope).or_insert(entries);
        }
    }

    let integrity = match object.get("integrity") {
        Some(value) => parse_module_integrity_map(value, base_url)?,
        None => HashMap::new(),
    };

    Ok(ImportMap {
        imports,
        scopes,
        integrity,
    })
}

/// Parse SRI metadata, keeping only the strongest supported algorithm.
/// Multiple hashes at that strongest level remain valid alternatives.
fn parse_sri_metadata(metadata: &str) -> Vec<(u8, String)> {
    let mut strongest = 0;
    let mut parsed = Vec::new();

    for item in metadata.split_ascii_whitespace() {
        let expression = item.split('?').next().unwrap_or("");
        let mut parts = expression.split('-');
        let algorithm = parts.next().unwrap_or("");
        let digest = parts.next().unwrap_or("");

        let strength = match algorithm.to_ascii_lowercase().as_str() {
            "sha256" => 1,
            "sha384" => 2,
            "sha512" => 3,
            _ => continue,
        };

        if strength > strongest {
            strongest = strength;
            parsed.clear();
        }

        if strength == strongest {
            parsed.push((strength, digest.to_owned()));
        }
    }

    parsed
}

/// Verify SRI metadata against the UTF-8 bytes supplied by the resource loader.
/// Metadata with no supported hash algorithm imposes no integrity requirement.
fn verify_integrity_metadata(bytes: &[u8], metadata: &str) -> bool {
    let parsed = parse_sri_metadata(metadata);

    let Some((strength, _)) = parsed.first() else {
        return true;
    };

    let actual = match strength {
        1 => BASE64_STANDARD.encode(Sha256::digest(bytes)),
        2 => BASE64_STANDARD.encode(Sha384::digest(bytes)),
        3 => BASE64_STANDARD.encode(Sha512::digest(bytes)),
        _ => return true,
    };

    parsed.iter().any(|(_, expected)| expected == &actual)
}

fn resolve_import_map_target(target: Option<&str>, key: &str) -> Result<String, JsError> {
    let target = target.ok_or_else(|| {
        JsError::Reference(format!(
            "Module specifier '{key}' is blocked by the import map"
        ))
    })?;

    Url::parse(target)
        .map(|url| url.to_string())
        .map_err(|error| {
            JsError::Reference(format!(
                "Import map target '{target}' for '{key}' is invalid: {error}"
            ))
        })
}

fn resolve_import_map_prefix_target(
    target: Option<&str>,
    suffix: &str,
    key: &str,
) -> Result<String, JsError> {
    let target = target.ok_or_else(|| {
        JsError::Reference(format!(
            "Module specifier '{key}' is blocked by the import map"
        ))
    })?;

    let target_url = Url::parse(target).map_err(|error| {
        JsError::Reference(format!(
            "Invalid import map prefix target '{target}': {error}"
        ))
    })?;

    let resolved = target_url.join(suffix).map_err(|error| {
        JsError::Reference(format!(
            "Could not resolve import-map suffix '{suffix}' for '{key}': {error}"
        ))
    })?;

    let resolved = resolved.to_string();
    if !resolved.starts_with(target) {
        return Err(JsError::Reference(format!(
            "Import map prefix target '{target}' for '{key}' would be escaped"
        )));
    }

    Ok(resolved)
}

fn resolve_import_map_match(
    entries: &HashMap<String, Option<String>>,
    specifier: &str,
    specifier_as_url: Option<&str>,
) -> Result<Option<String>, JsError> {
    if let Some(target) = entries.get(specifier) {
        return resolve_import_map_target(target.as_deref(), specifier).map(Some);
    }

    let prefix_allowed = specifier_as_url.map(is_special_url).unwrap_or(true);

    if !prefix_allowed {
        return Ok(None);
    }

    let prefix_match = entries
        .iter()
        .filter(|(key, _)| key.ends_with('/') && specifier.starts_with(key.as_str()))
        .max_by_key(|(key, _)| key.len());

    let Some((key, target)) = prefix_match else {
        return Ok(None);
    };

    resolve_import_map_prefix_target(target.as_deref(), &specifier[key.len()..], key).map(Some)
}

fn resolve_module_specifier_with_record(
    referrer: &str,
    specifier: &str,
    import_map: &ImportMap,
) -> Result<(String, SpecifierResolutionRecord), JsError> {
    let referrer_url = Url::parse(referrer)
        .map_err(|error| JsError::Reference(format!("Invalid module referrer URL: {error}")))?;
    let serialized_base_url = referrer_url.to_string();

    let specifier_as_url = if specifier.starts_with('/')
        || specifier.starts_with("./")
        || specifier.starts_with("../")
    {
        referrer_url.join(specifier).ok()
    } else {
        Url::parse(specifier).ok()
    };

    let normalized_specifier = specifier_as_url
        .as_ref()
        .map(Url::to_string)
        .unwrap_or_else(|| specifier.to_owned());

    let as_url_string = specifier_as_url.as_ref().map(Url::to_string);

    let mut matching_scopes: Vec<_> = import_map
        .scopes
        .iter()
        .filter(|(scope, _)| scope_matches_referrer(scope, &serialized_base_url))
        .collect();
    matching_scopes.sort_by_key(|(scope, _)| std::cmp::Reverse(scope.len()));

    let mut resolved = None;

    for (_, entries) in matching_scopes {
        if let Some(value) =
            resolve_import_map_match(entries, &normalized_specifier, as_url_string.as_deref())?
        {
            resolved = Some(value);
            break;
        }
    }

    if resolved.is_none() {
        resolved = resolve_import_map_match(
            &import_map.imports,
            &normalized_specifier,
            as_url_string.as_deref(),
        )?;
    }

    let resolved = match resolved {
        Some(value) => value,
        None => match specifier_as_url {
            Some(url) => url.to_string(),
            None => {
                return Err(JsError::Type(format!(
                    "Unmapped bare module specifier '{specifier}' from '{referrer}'"
                )));
            }
        },
    };

    let record = SpecifierResolutionRecord {
        serialized_base_url,
        specifier: normalized_specifier,
        specifier_as_url: as_url_string,
    };

    Ok((resolved, record))
}

#[cfg(test)]
fn resolve_module_specifier(
    referrer: &str,
    specifier: &str,
    import_map: &ImportMap,
) -> Result<String, JsError> {
    resolve_module_specifier_with_record(referrer, specifier, import_map)
        .map(|(resolved, _)| resolved)
}

#[derive(Debug)]
struct ScriptModuleResolver {
    loader: Option<Rc<dyn ScriptResourceLoader>>,
    preloaded: RefCell<Option<ModuleSource>>,
    import_map: ImportMap,
    fetch_options: ScriptResourceFetchOptions,
    document_url: Option<String>,
    resolved_module_set: Rc<RefCell<HashSet<SpecifierResolutionRecord>>>,
}

impl ModuleResolver for ScriptModuleResolver {
    fn resolve(&self, referrer: &str, specifier: &str) -> Result<String, JsError> {
        let (resolved, record) =
            resolve_module_specifier_with_record(referrer, specifier, &self.import_map)?;
        self.resolved_module_set.borrow_mut().insert(record);
        Ok(resolved)
    }

    fn load(&self, canonical_url: &str, max_bytes: usize) -> Result<String, JsError> {
        self.load_module(canonical_url, max_bytes)
            .map(|module| module.source)
    }

    fn load_module(&self, canonical_url: &str, max_bytes: usize) -> Result<ModuleSource, JsError> {
        let cached = self.preloaded.borrow_mut().take();

        if let Some(source) = cached {
            if source.canonical_url == canonical_url {
                return Ok(source);
            }

            *self.preloaded.borrow_mut() = Some(source);
        }

        let loader = self.loader.as_ref().ok_or_else(|| {
            JsError::Type(format!(
                "No external script resource loader is configured for module '{canonical_url}'"
            ))
        })?;

        let request = ScriptResourceRequest {
            src: canonical_url.to_owned(),
            origin: serialized_document_origin(self.document_url.as_deref()),
            base_url: None,
            max_bytes: max_bytes.min(MAX_SCRIPT_RESOURCE_BYTES),
        };

        let fetched = loader
            .load_with_options(&request, &self.fetch_options)
            .map_err(script_resource_error_to_js_error)?;

        let ScriptResourceFetchResponse {
            response,
            cors_validated,
        } = fetched;

        validate_external_module_response_metadata(&response, request.max_bytes)?;

        verify_script_resource_response(
            &response,
            &self.fetch_options,
            cors_validated,
            Some(canonical_url),
            self.document_url.as_deref(),
            self.import_map
                .integrity
                .get(canonical_url)
                .map(String::as_str),
        )?;

        let final_url = response.final_url.as_deref().unwrap_or(canonical_url);

        Ok(ModuleSource {
            canonical_url: canonicalize_absolute_module_url(final_url)?,
            source: response.body,
        })
    }
}

/// Evaluate a module script and all its static dependencies.
fn evaluate_module_response(
    runtime: &mut JsRuntime,
    environment: &DomEnvironment,
    response: ScriptResourceResponse,
    fetch_options: ScriptResourceFetchOptions,
) -> Result<(), JsError> {
    let entry_url = response
        .final_url
        .as_deref()
        .unwrap_or(INLINE_MODULE_FALLBACK_URL);

    let canonical_url = canonicalize_absolute_module_url(entry_url)?;

    let resolver = ScriptModuleResolver {
        loader: environment.script_resource_loader.clone(),
        preloaded: RefCell::new(Some(ModuleSource {
            canonical_url: canonical_url.clone(),
            source: response.body,
        })),
        import_map: environment.import_map.borrow().clone(),
        fetch_options,
        document_url: environment.document_base_url.clone(),
        resolved_module_set: Rc::clone(&environment.resolved_module_set),
    };

    let graph = ModuleGraph::build(canonical_url, &resolver)?;
    runtime.evaluate_module_graph(&graph)?;
    Ok(())
}

fn script_resource_error_to_js_error(error: ScriptResourceError) -> JsError {
    let message = match error {
        ScriptResourceError::InvalidUrl(message) => {
            format!("Invalid external script URL: {message}")
        }
        ScriptResourceError::Blocked(message) => {
            format!("External script request blocked: {message}")
        }
        ScriptResourceError::NotFound(message) => {
            format!("External script not found: {message}")
        }
        ScriptResourceError::Failed(message) => {
            format!("External script loading failed: {message}")
        }
        ScriptResourceError::TooLarge { limit } => {
            format!("External script exceeds the {limit}-byte limit")
        }
    };

    JsError::Type(message)
}

fn collect_html_script_nodes_in_subtree(document: &Document, root: NodeId) -> Vec<NodeId> {
    let mut scripts = Vec::new();
    let mut pending = vec![root];

    while let Some(id) = pending.pop() {
        let Some(node) = document.get(id) else {
            continue;
        };

        if node.element().is_some_and(|element| {
            element.namespace == ElementNamespace::Html && element.tag_name == "script"
        }) {
            scripts.push(id);
            continue;
        }

        // Template contents are detached fragments, not ordinary descendants.
        pending.extend(node.children().iter().rev().copied());
    }

    scripts
}

fn execute_dynamic_scripts(
    environment: &Rc<DomEnvironment>,
    script_ids: &[NodeId],
    context: &mut CallContext<'_>,
) -> Result<(), JsError> {
    for &id in script_ids {
        if environment.attempted_scripts.borrow().contains(&id) {
            continue;
        }

        let data = {
            let document = borrow_document(environment)?;
            inline_script_data(&document, id)
        };

        let data = match data {
            Ok(data) => data,
            Err(error) => {
                environment.attempted_scripts.borrow_mut().insert(id);
                let mut report = environment.dynamic_script_report.borrow_mut();
                report.discovered += 1;
                let script_index = report.discovered;
                report.errors.push(ScriptExecutionError {
                    script_index,
                    error,
                });
                continue;
            }
        };

        // Inserting into a detached parent does not start a script.
        if !data.connected {
            continue;
        }

        environment.attempted_scripts.borrow_mut().insert(id);

        let script_index = {
            let mut report = environment.dynamic_script_report.borrow_mut();
            report.discovered += 1;
            report.discovered
        };

        if !environment.scripting_enabled || !data.classic_type {
            environment.dynamic_script_report.borrow_mut().skipped += 1;
            continue;
        }

        let script_source = match data.src.as_deref() {
            Some(src) => {
                match load_external_script_source(
                    environment,
                    src,
                    data.integrity.as_deref(),
                    None,
                    script_resource_fetch_options(data.crossorigin.as_deref(), false),
                ) {
                    Ok(source) => source,
                    Err(error) => {
                        environment.dynamic_script_report.borrow_mut().errors.push(
                            ScriptExecutionError {
                                script_index,
                                error,
                            },
                        );
                        continue;
                    }
                }
            }
            None => data.inline_source,
        };

        // Dynamic scripts run in global scope with the caller's active
        // instruction budget.
        match context.evaluate_script(&script_source) {
            Ok(_) => {
                environment.dynamic_script_report.borrow_mut().executed += 1;
            }
            Err(error) => {
                environment
                    .dynamic_script_report
                    .borrow_mut()
                    .errors
                    .push(ScriptExecutionError {
                        script_index,
                        error,
                    });
            }
        }
    }

    Ok(())
}

fn node_is_connected(document: &Document, id: NodeId) -> bool {
    let root = document.root();
    let mut current = Some(id);

    while let Some(current_id) = current {
        if current_id == root {
            return true;
        }

        current = document.get(current_id).and_then(|node| node.parent());
    }

    false
}

fn script_text_content(document: &Document, id: NodeId) -> Result<String, JsError> {
    let node = document
        .get(id)
        .ok_or_else(|| JsError::Type("Invalid script element".into()))?;

    let mut pending = node.children().iter().rev().copied().collect::<Vec<_>>();
    let mut output = String::new();

    while let Some(current) = pending.pop() {
        let child = document
            .get(current)
            .ok_or_else(|| JsError::Type("Invalid script child".into()))?;

        match child.kind() {
            NodeKind::Text(value) => output.push_str(value),
            NodeKind::Element(_) | NodeKind::DocumentFragment => {
                pending.extend(child.children().iter().rev().copied());
            }
            _ => {}
        }
    }

    Ok(output)
}

fn is_module_script_type(script_type: Option<&str>) -> bool {
    script_type.is_some_and(|value| value.trim().eq_ignore_ascii_case("module"))
}

fn is_import_map_script_type(script_type: Option<&str>) -> bool {
    script_type.is_some_and(|value| value.trim().eq_ignore_ascii_case("importmap"))
}

fn is_classic_javascript_type(script_type: Option<&str>) -> bool {
    let Some(script_type) = script_type else {
        return true;
    };

    let essence = script_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    essence.is_empty()
        || matches!(
            essence.as_str(),
            "application/ecmascript"
                | "application/javascript"
                | "application/x-ecmascript"
                | "application/x-javascript"
                | "text/ecmascript"
                | "text/javascript"
                | "text/javascript1.0"
                | "text/javascript1.1"
                | "text/javascript1.2"
                | "text/javascript1.3"
                | "text/javascript1.4"
                | "text/javascript1.5"
                | "text/jscript"
                | "text/livescript"
                | "text/x-ecmascript"
                | "text/x-javascript"
        )
}

const MAX_DOM_NODE_PROPERTIES: usize = 10_000;

#[derive(Clone, Debug, Default)]
struct DomNodeProperties {
    properties: HashMap<String, JsValue>,
    accessors: HashMap<String, katz_js::HostAccessorDescriptor>,
    non_enumerable: HashSet<String>,
}

#[derive(Clone, Debug)]
struct DomNode {
    environment: Rc<DomEnvironment>,
    id: NodeId,
    prototype_override: RefCell<Option<Option<JsValue>>>,
    properties: Rc<RefCell<DomNodeProperties>>,
    style: Rc<RefCell<Option<Rc<DomStyleDeclaration>>>>,
}

#[derive(Clone, Debug)]
struct DomStyleDeclaration {
    environment: Weak<DomEnvironment>,
    node_id: NodeId,
    expandos: Rc<RefCell<HashMap<String, JsValue>>>,
}

#[derive(Clone, Debug)]
struct CssStyleEntry {
    name: String,
    value: String,
    important: bool,
}

impl DomNode {
    fn style_declaration(&self) -> Result<Rc<DomStyleDeclaration>, JsError> {
        let mut cached = self
            .style
            .try_borrow_mut()
            .map_err(|_| JsError::Type("DOM style cache is already borrowed".into()))?;

        if let Some(style) = cached.as_ref() {
            return Ok(style.clone());
        }

        let style = Rc::new(DomStyleDeclaration {
            environment: Rc::downgrade(&self.environment),
            node_id: self.id,
            expandos: Rc::new(RefCell::new(HashMap::new())),
        });
        *cached = Some(style.clone());
        Ok(style)
    }
}

fn set_dom_node_expando(node: &DomNode, property: &str, value: JsValue) -> Result<(), JsError> {
    let already_own = {
        let properties = node
            .properties
            .try_borrow()
            .map_err(|_| JsError::Type("DOM node properties are already borrowed".into()))?;
        properties.properties.contains_key(property) || properties.accessors.contains_key(property)
    };

    // Do not turn native DOM methods or read-only native properties into
    // expandos merely because they reach the generic setter.
    if !already_own && !matches!(node.get(property)?, JsValue::Undefined) {
        return Err(JsError::Type(format!(
            "DOM property '{property}' is read-only"
        )));
    }

    let mut properties = node
        .properties
        .try_borrow_mut()
        .map_err(|_| JsError::Type("DOM node properties are already borrowed".into()))?;

    if properties.accessors.contains_key(property) {
        return Err(JsError::Type(format!(
            "DOM property '{property}' has no setter"
        )));
    }

    if !properties.properties.contains_key(property) {
        if properties.properties.len() + properties.accessors.len() >= MAX_DOM_NODE_PROPERTIES {
            return Err(JsError::LimitExceeded("DOM node properties"));
        }
        properties.non_enumerable.remove(property);
    }

    properties.properties.insert(property.to_owned(), value);
    Ok(())
}

/// Clone a parsed node into another Document. NodeIds are document-local,
/// so nodes from fragment parsing must never be inserted directly.
fn clone_node_into_document(
    source: &Document,
    destination: &mut Document,
    source_id: NodeId,
) -> Result<Option<NodeId>, JsError> {
    let source_node = source
        .get(source_id)
        .ok_or_else(|| JsError::Type("Invalid parsed fragment node".into()))?;

    let kind = source_node.kind().clone();
    let children = source_node.children().to_vec();
    let template_contents = source_node.template_contents();

    let clone_id = match kind {
        NodeKind::Document | NodeKind::DocumentType { .. } => return Ok(None),

        NodeKind::DocumentFragment => destination.create_document_fragment(),

        NodeKind::Element(element) => destination.create_element_in_namespace(
            element.namespace,
            element.tag_name,
            element.attributes,
        ),

        NodeKind::Text(value) => destination.create_text(value),
        NodeKind::Comment(value) => destination.create_comment(value),

        NodeKind::ProcessingInstruction { target, data } => {
            destination.create_processing_instruction(target, data)
        }
    };

    for child_id in children {
        if let Some(cloned_child) = clone_node_into_document(source, destination, child_id)? {
            destination
                .insert_node_before(clone_id, cloned_child, None)
                .map_err(dom_error)?;
        }
    }

    // HTML template children belong to a separate contents fragment.
    if let Some(source_contents) = template_contents {
        let source_children = source
            .get(source_contents)
            .ok_or_else(|| JsError::Type("Invalid template contents".into()))?
            .children()
            .to_vec();

        let destination_contents = destination
            .get(clone_id)
            .and_then(|node| node.template_contents())
            .ok_or_else(|| JsError::Type("Cloned template has no contents".into()))?;

        for source_child in source_children {
            if let Some(cloned_child) = clone_node_into_document(source, destination, source_child)?
            {
                destination
                    .insert_node_before(destination_contents, cloned_child, None)
                    .map_err(dom_error)?;
            }
        }
    }

    Ok(Some(clone_id))
}

/// Implements Element.insertAdjacentHTML(). Fragment-parsed scripts are
/// marked as already started: insertAdjacentHTML must not execute them.
fn insert_adjacent_html(
    environment: &Rc<DomEnvironment>,
    target_id: NodeId,
    position: &str,
    markup: &str,
) -> Result<(), JsError> {
    let position = position.trim().to_ascii_lowercase();

    let (parent_id, reference_id, namespace, context_tag) = {
        let document = borrow_document(environment)?;

        let target = document
            .get(target_id)
            .ok_or_else(|| JsError::Type("Invalid insertAdjacentHTML target".into()))?;

        let target_element = target
            .element()
            .ok_or_else(|| JsError::Type("insertAdjacentHTML requires an Element".into()))?;

        match position.as_str() {
            "afterbegin" => (
                target_id,
                target.children().first().copied(),
                target_element.namespace,
                target_element.tag_name.clone(),
            ),

            "beforeend" => (
                target_id,
                None,
                target_element.namespace,
                target_element.tag_name.clone(),
            ),

            "beforebegin" | "afterend" => {
                let Some(parent_id) = target.parent() else {
                    // Outer positions on a detached element do nothing.
                    return Ok(());
                };

                let parent = document
                    .get(parent_id)
                    .ok_or_else(|| JsError::Type("Invalid insertion parent".into()))?;

                let reference = if position == "beforebegin" {
                    Some(target_id)
                } else {
                    let siblings = parent.children();
                    let index =
                        siblings
                            .iter()
                            .position(|id| *id == target_id)
                            .ok_or_else(|| {
                                JsError::Type("Target is detached from its parent".into())
                            })?;

                    siblings.get(index + 1).copied()
                };

                let (namespace, context_tag) = match parent.element() {
                    Some(element) => (element.namespace, element.tag_name.clone()),
                    None => (ElementNamespace::Html, "body".to_owned()),
                };

                (parent_id, reference, namespace, context_tag)
            }

            _ => {
                return Err(JsError::Type(
                    "insertAdjacentHTML position must be beforebegin, afterbegin, beforeend, or afterend"
                        .into(),
                ));
            }
        }
    };

    let parsed = katz_html::parse_fragment_in_namespace_with_scripting(
        markup,
        namespace,
        &context_tag,
        environment.scripting_enabled,
    );

    let parsed_root = parsed.root();
    let parsed_children = parsed
        .get(parsed_root)
        .ok_or_else(|| JsError::Type("Invalid parsed fragment root".into()))?
        .children()
        .to_vec();

    // Clone the fragment into the active page's document. The fragment
    // parser owns a separate Document and its NodeIds cannot be reused.
    let cloned_children = {
        let mut destination = borrow_document_mut(environment)?;
        let mut clones = Vec::new();

        for source_id in parsed_children {
            if let Some(clone_id) = clone_node_into_document(&parsed, &mut destination, source_id)?
            {
                clones.push(clone_id);
            }
        }

        clones
    };

    // Scripts introduced by an HTML fragment insertion are inert, including
    // if those same nodes are moved elsewhere later.
    let inert_script_ids = {
        let document = borrow_document(environment)?;

        cloned_children
            .iter()
            .flat_map(|id| collect_html_script_nodes_in_subtree(&document, *id))
            .collect::<Vec<_>>()
    };

    environment
        .attempted_scripts
        .borrow_mut()
        .extend(inert_script_ids);

    // Reusing the same reference preserves the source fragment's node order.
    for child_id in cloned_children {
        borrow_document_mut(environment)?
            .insert_node_before(parent_id, child_id, reference_id)
            .map_err(dom_error)?;
    }

    Ok(())
}

/// Implements ParentNode.prepend(). Non-Node arguments are converted to
/// Text nodes; inserted script nodes use the normal dynamic-script path.
fn prepend_dom_nodes(
    environment: &Rc<DomEnvironment>,
    parent_id: NodeId,
    arguments: &[JsValue],
    context: &mut CallContext<'_>,
) -> Result<(), JsError> {
    if arguments.is_empty() {
        return Ok(());
    }

    let mut nodes = Vec::with_capacity(arguments.len());

    for value in arguments {
        let child_id = match value {
            JsValue::HostObject(_) => node_id_from_value(value, environment)?,
            _ => borrow_document_mut(environment)?.create_text(value.to_js_string()),
        };

        nodes.push(child_id);
    }

    let mut reference_id = {
        let document = borrow_document(environment)?;
        let parent = document
            .get(parent_id)
            .ok_or_else(|| JsError::Type("Invalid prepend parent".into()))?;

        if !matches!(
            parent.kind(),
            NodeKind::Document | NodeKind::DocumentFragment | NodeKind::Element(_)
        ) {
            return Err(JsError::Type(
                "prepend parent cannot contain children".into(),
            ));
        }

        parent.children().first().copied()
    };

    let script_ids = {
        let document = borrow_document(environment)?;

        nodes
            .iter()
            .flat_map(|id| collect_html_script_nodes_in_subtree(&document, *id))
            .collect::<Vec<_>>()
    };

    for child_id in nodes {
        // A DocumentFragment expands into its children during insertion.
        // Snapshot those identities first because the fragment becomes empty.
        let inserted_ids = {
            let document = borrow_document(environment)?;
            let child = document
                .get(child_id)
                .ok_or_else(|| JsError::Type("Invalid prepend child".into()))?;

            if matches!(child.kind(), NodeKind::DocumentFragment) {
                child.children().to_vec()
            } else {
                vec![child_id]
            }
        };

        {
            let mut document = borrow_document_mut(environment)?;
            document
                .insert_node_before(parent_id, child_id, reference_id)
                .map_err(dom_error)?;
        }

        // Text insertion may merge a newly created Text node into its
        // previous sibling. Find the last inserted node that still exists.
        // If every inserted text node merged, keep the current reference.
        let next_reference = {
            let document = borrow_document(environment)?;
            let parent = document
                .get(parent_id)
                .ok_or_else(|| JsError::Type("Invalid prepend parent".into()))?;

            let children = parent.children();

            inserted_ids
                .iter()
                .rev()
                .find_map(|inserted_id| children.iter().position(|id| id == inserted_id))
                .map(|index| children.get(index + 1).copied())
        };

        if let Some(next_reference) = next_reference {
            reference_id = next_reference;
        }
    }

    execute_dynamic_scripts(environment, &script_ids, context)?;
    Ok(())
}

const MAX_MUTATION_OBSERVERS: usize = 1024;
const MAX_MUTATION_RECORDS_PER_OBSERVER: usize = 4096;
const MAX_MUTATION_CALLBACKS_PER_CHECKPOINT: usize = 1024;

#[derive(Clone, Debug)]
struct MutationObservation {
    target: NodeId,
    child_list: bool,
    attributes: bool,
    character_data: bool,
    subtree: bool,
    attribute_old_value: bool,
    character_data_old_value: bool,
}

#[derive(Clone, Debug)]
struct PendingMutationRecord {
    mutation_type: String,
    target: NodeId,
    added_nodes: Vec<NodeId>,
    removed_nodes: Vec<NodeId>,
    attribute_name: Option<String>,
    old_value: Option<String>,
}

#[derive(Debug)]
struct MutationObserverState {
    callback: JsValue,
    observations: Vec<MutationObservation>,
    records: Vec<PendingMutationRecord>,
}

#[derive(Debug)]
struct MutationObserverHost {
    environment: Weak<DomEnvironment>,
    state: Rc<RefCell<MutationObserverState>>,
    prototype_override: RefCell<Option<JsValue>>,
}

#[derive(Debug)]
struct MutationRecordHost {
    environment: Rc<DomEnvironment>,
    record: PendingMutationRecord,
}

fn mutation_option(options: Option<&JsValue>, name: &str) -> bool {
    let Some(value) = options.and_then(|value| value.get_own_property(name)) else {
        return false;
    };

    match value {
        JsValue::Undefined | JsValue::Null => false,
        JsValue::Boolean(value) => value,
        JsValue::Number(value) => value != 0.0 && !value.is_nan(),
        JsValue::String(value) => !value.is_empty(),
        _ => true,
    }
}

fn mutation_nodes_value(
    environment: &Rc<DomEnvironment>,
    nodes: &[NodeId],
) -> Result<JsValue, JsError> {
    let mut values = Vec::with_capacity(nodes.len());
    for id in nodes {
        values.push(wrap_node(environment, *id)?);
    }
    JsValue::array(values)
}

fn mutation_record_value(
    environment: &Rc<DomEnvironment>,
    record: PendingMutationRecord,
) -> JsValue {
    let host: Rc<dyn HostObject> = Rc::new(MutationRecordHost {
        environment: environment.clone(),
        record,
    });
    JsValue::HostObject(host)
}

fn mutation_records_value(
    environment: &Rc<DomEnvironment>,
    records: Vec<PendingMutationRecord>,
) -> Result<JsValue, JsError> {
    let values = records
        .into_iter()
        .map(|record| mutation_record_value(environment, record))
        .collect();
    JsValue::array(values)
}

impl HostObject for MutationRecordHost {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn get(&self, property: &str) -> Result<JsValue, JsError> {
        match property {
            "type" => Ok(JsValue::String(self.record.mutation_type.clone())),
            "target" => wrap_node(&self.environment, self.record.target),
            "addedNodes" => mutation_nodes_value(&self.environment, &self.record.added_nodes),
            "removedNodes" => mutation_nodes_value(&self.environment, &self.record.removed_nodes),
            "attributeName" => Ok(self
                .record
                .attribute_name
                .clone()
                .map(JsValue::String)
                .unwrap_or(JsValue::Null)),
            "attributeNamespace" | "previousSibling" | "nextSibling" => Ok(JsValue::Null),
            "oldValue" => Ok(self
                .record
                .old_value
                .clone()
                .map(JsValue::String)
                .unwrap_or(JsValue::Null)),
            _ => Ok(JsValue::Undefined),
        }
    }

    fn set(&self, property: &str, _value: JsValue) -> Result<(), JsError> {
        Err(JsError::Type(format!(
            "MutationRecord property '{property}' is read-only"
        )))
    }
}

impl HostObject for MutationObserverHost {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn prototype(&self) -> Option<JsValue> {
        self.prototype_override.try_borrow().ok()?.clone()
    }

    fn set_prototype(&self, prototype: Option<JsValue>) -> Result<bool, JsError> {
        *self.prototype_override.try_borrow_mut().map_err(|_| {
            JsError::Type("MutationObserver prototype is already borrowed".into())
        })? = prototype;
        Ok(true)
    }

    fn get(&self, property: &str) -> Result<JsValue, JsError> {
        match property {
            "observe" => {
                let state = self.state.clone();
                let environment = self.environment.clone();

                Ok(JsValue::native_function("observe", move |arguments| {
                    let target = arguments.first().ok_or_else(|| {
                        JsError::Type("MutationObserver.observe requires a target".into())
                    })?;
                    let environment = environment.upgrade().ok_or_else(|| {
                        JsError::Type("MutationObserver document is unavailable".into())
                    })?;
                    let target_id = node_id_from_value(target, &environment)?;
                    let options = arguments.get(1);

                    let child_list = mutation_option(options, "childList");
                    let attribute_old_value = mutation_option(options, "attributeOldValue");
                    let character_data_old_value =
                        mutation_option(options, "characterDataOldValue");
                    let attributes = mutation_option(options, "attributes") || attribute_old_value;
                    let character_data =
                        mutation_option(options, "characterData") || character_data_old_value;
                    let subtree = mutation_option(options, "subtree");

                    if !child_list && !attributes && !character_data {
                        return Err(JsError::Type(
                            "MutationObserver.observe requires childList, attributes, or characterData"
                                .into(),
                        ));
                    }

                    let observation = MutationObservation {
                        target: target_id,
                        child_list,
                        attributes,
                        character_data,
                        subtree,
                        attribute_old_value,
                        character_data_old_value,
                    };

                    let mut state = state.try_borrow_mut().map_err(|_| {
                        JsError::Type("MutationObserver state is already borrowed".into())
                    })?;

                    if let Some(existing) = state
                        .observations
                        .iter_mut()
                        .find(|existing| existing.target == target_id)
                    {
                        *existing = observation;
                    } else {
                        if state.observations.len() >= MAX_MUTATION_OBSERVERS {
                            return Err(JsError::LimitExceeded(
                                "observations per MutationObserver",
                            ));
                        }
                        state.observations.push(observation);
                    }

                    Ok(JsValue::Undefined)
                }))
            }
            "disconnect" => {
                let state = self.state.clone();
                Ok(JsValue::native_function("disconnect", move |_| {
                    let mut state = state.try_borrow_mut().map_err(|_| {
                        JsError::Type("MutationObserver state is already borrowed".into())
                    })?;
                    state.observations.clear();
                    state.records.clear();
                    Ok(JsValue::Undefined)
                }))
            }
            "takeRecords" => {
                let state = self.state.clone();
                let environment = self.environment.clone();

                Ok(JsValue::native_function("takeRecords", move |_| {
                    let records = {
                        let mut state = state.try_borrow_mut().map_err(|_| {
                            JsError::Type("MutationObserver state is already borrowed".into())
                        })?;
                        std::mem::take(&mut state.records)
                    };

                    let environment = environment.upgrade().ok_or_else(|| {
                        JsError::Type("MutationObserver document is unavailable".into())
                    })?;
                    mutation_records_value(&environment, records)
                }))
            }
            _ => Ok(JsValue::Undefined),
        }
    }

    fn set(&self, property: &str, _value: JsValue) -> Result<(), JsError> {
        Err(JsError::Type(format!(
            "MutationObserver property '{property}' is read-only"
        )))
    }
}

fn mutation_observation_matches(
    document: &Document,
    observation: &MutationObservation,
    target: NodeId,
) -> bool {
    let mut current = Some(target);

    while let Some(id) = current {
        if id == observation.target {
            return true;
        }

        if !observation.subtree {
            return false;
        }

        current = document.get(id).and_then(|node| node.parent());
    }

    false
}

fn queue_dom_mutation(environment: &Rc<DomEnvironment>, record: PendingMutationRecord) {
    let observers = {
        let Ok(mut registered) = environment.mutation_observers.try_borrow_mut() else {
            return;
        };
        registered.retain(|observer| observer.upgrade().is_some());
        registered
            .iter()
            .filter_map(Weak::upgrade)
            .collect::<Vec<_>>()
    };

    if observers.is_empty() {
        return;
    }

    let Ok(document) = borrow_document(environment) else {
        return;
    };

    for observer in observers {
        let Ok(mut state) = observer.state.try_borrow_mut() else {
            continue;
        };

        let mut matched = false;
        let mut wants_old_value = false;

        for observation in &state.observations {
            let enabled = match record.mutation_type.as_str() {
                "childList" => observation.child_list,
                "attributes" => observation.attributes,
                "characterData" => observation.character_data,
                _ => false,
            };

            if enabled && mutation_observation_matches(&document, observation, record.target) {
                matched = true;
                wants_old_value |= match record.mutation_type.as_str() {
                    "attributes" => observation.attribute_old_value,
                    "characterData" => observation.character_data_old_value,
                    _ => false,
                };
            }
        }

        if matched && state.records.len() < MAX_MUTATION_RECORDS_PER_OBSERVER {
            let mut queued = record.clone();
            if !wants_old_value {
                queued.old_value = None;
            }
            state.records.push(queued);
        }
    }
}

fn queue_child_list_mutation(
    environment: &Rc<DomEnvironment>,
    target: NodeId,
    added_nodes: Vec<NodeId>,
    removed_nodes: Vec<NodeId>,
) {
    if added_nodes.is_empty() && removed_nodes.is_empty() {
        return;
    }

    queue_dom_mutation(
        environment,
        PendingMutationRecord {
            mutation_type: "childList".to_owned(),
            target,
            added_nodes,
            removed_nodes,
            attribute_name: None,
            old_value: None,
        },
    );
}

fn queue_attribute_mutation(
    environment: &Rc<DomEnvironment>,
    target: NodeId,
    name: String,
    old_value: String,
) {
    queue_dom_mutation(
        environment,
        PendingMutationRecord {
            mutation_type: "attributes".to_owned(),
            target,
            added_nodes: Vec::new(),
            removed_nodes: Vec::new(),
            attribute_name: Some(name),
            old_value: Some(old_value),
        },
    );
}

fn queue_character_data_mutation(
    environment: &Rc<DomEnvironment>,
    target: NodeId,
    old_value: String,
) {
    queue_dom_mutation(
        environment,
        PendingMutationRecord {
            mutation_type: "characterData".to_owned(),
            target,
            added_nodes: Vec::new(),
            removed_nodes: Vec::new(),
            attribute_name: None,
            old_value: Some(old_value),
        },
    );
}

const MAX_TREE_WALKER_NODES: usize = 1_000_000;

#[derive(Debug)]
struct NodeFilterHost;

impl HostObject for NodeFilterHost {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn get(&self, property: &str) -> Result<JsValue, JsError> {
        let value = match property {
            "FILTER_ACCEPT" => 1.0,
            "FILTER_REJECT" => 2.0,
            "FILTER_SKIP" => 3.0,
            "SHOW_ALL" => u32::MAX as f64,
            "SHOW_ELEMENT" => 0x1 as f64,
            "SHOW_ATTRIBUTE" => 0x2 as f64,
            "SHOW_TEXT" => 0x4 as f64,
            "SHOW_CDATA_SECTION" => 0x8 as f64,
            "SHOW_ENTITY_REFERENCE" => 0x10 as f64,
            "SHOW_ENTITY" => 0x20 as f64,
            "SHOW_PROCESSING_INSTRUCTION" => 0x40 as f64,
            "SHOW_COMMENT" => 0x80 as f64,
            "SHOW_DOCUMENT" => 0x100 as f64,
            "SHOW_DOCUMENT_TYPE" => 0x200 as f64,
            "SHOW_DOCUMENT_FRAGMENT" => 0x400 as f64,
            "SHOW_NOTATION" => 0x800 as f64,
            _ => return Ok(JsValue::Undefined),
        };
        Ok(JsValue::Number(value))
    }

    fn set(&self, property: &str, _value: JsValue) -> Result<(), JsError> {
        Err(JsError::Type(format!(
            "NodeFilter property '{property}' is read-only"
        )))
    }
}

#[derive(Debug)]
struct TreeWalkerState {
    environment: Rc<DomEnvironment>,
    root: NodeId,
    current_node: Cell<NodeId>,
    what_to_show: u32,
}

#[derive(Debug)]
struct TreeWalkerHost {
    state: Rc<TreeWalkerState>,
}

#[derive(Clone, Copy)]
enum TreeWalkerAction {
    Parent,
    FirstChild,
    LastChild,
    PreviousSibling,
    NextSibling,
    PreviousNode,
    NextNode,
}

fn treewalker_order(document: &Document, root: NodeId) -> Vec<NodeId> {
    let mut ordered = Vec::new();
    let mut pending = vec![root];

    while let Some(id) = pending.pop() {
        if ordered.len() >= MAX_TREE_WALKER_NODES {
            break;
        }

        ordered.push(id);

        if let Some(node) = document.get(id) {
            pending.extend(node.children().iter().rev().copied());
        }
    }

    ordered
}

fn treewalker_node_is_shown(document: &Document, id: NodeId, mask: u32) -> bool {
    let Some(node) = document.get(id) else {
        return false;
    };

    let kind = node_type(node.kind());
    if kind == 0 || kind > 32 {
        return false;
    }

    let bit = 1u32 << (kind - 1);
    mask & bit != 0
}

fn treewalker_move(
    state: &Rc<TreeWalkerState>,
    action: TreeWalkerAction,
) -> Result<JsValue, JsError> {
    let document = borrow_document(&state.environment)?;
    let current = state.current_node.get();
    let root = state.root;
    let mask = state.what_to_show;

    let candidate = match action {
        TreeWalkerAction::Parent => {
            if current == root {
                None
            } else {
                let mut ancestor = document.get(current).and_then(|node| node.parent());
                let mut found = None;

                while let Some(id) = ancestor {
                    if treewalker_node_is_shown(&document, id, mask) {
                        found = Some(id);
                        break;
                    }
                    if id == root {
                        break;
                    }
                    ancestor = document.get(id).and_then(|node| node.parent());
                }

                found
            }
        }

        TreeWalkerAction::FirstChild => treewalker_order(&document, current)
            .into_iter()
            .skip(1)
            .find(|id| treewalker_node_is_shown(&document, *id, mask)),

        TreeWalkerAction::LastChild => treewalker_order(&document, current)
            .into_iter()
            .skip(1)
            .rev()
            .find(|id| treewalker_node_is_shown(&document, *id, mask)),

        TreeWalkerAction::PreviousSibling | TreeWalkerAction::NextSibling => {
            if current == root {
                None
            } else if let Some(parent_id) = document.get(current).and_then(|node| node.parent()) {
                let siblings = document
                    .get(parent_id)
                    .map(|parent| parent.children())
                    .unwrap_or_default();

                if let Some(position) = siblings.iter().position(|id| *id == current) {
                    let candidates: Box<dyn Iterator<Item = &NodeId>> = match action {
                        TreeWalkerAction::PreviousSibling => {
                            Box::new(siblings[..position].iter().rev())
                        }
                        _ => Box::new(siblings[position + 1..].iter()),
                    };

                    candidates
                        .copied()
                        .find(|id| treewalker_node_is_shown(&document, *id, mask))
                } else {
                    None
                }
            } else {
                None
            }
        }

        TreeWalkerAction::NextNode | TreeWalkerAction::PreviousNode => {
            let ordered = treewalker_order(&document, root);

            if let Some(position) = ordered.iter().position(|id| *id == current) {
                match action {
                    TreeWalkerAction::NextNode => ordered
                        .iter()
                        .skip(position + 1)
                        .copied()
                        .find(|id| treewalker_node_is_shown(&document, *id, mask)),
                    _ => {
                        ordered[..position].iter().rev().copied().find(|id| {
                            *id != root && treewalker_node_is_shown(&document, *id, mask)
                        })
                    }
                }
            } else {
                None
            }
        }
    };

    drop(document);

    match candidate {
        Some(id) => {
            state.current_node.set(id);
            wrap_node(&state.environment, id)
        }
        None => Ok(JsValue::Null),
    }
}

impl HostObject for TreeWalkerHost {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn get(&self, property: &str) -> Result<JsValue, JsError> {
        match property {
            "root" => wrap_node(&self.state.environment, self.state.root),
            "currentNode" => wrap_node(&self.state.environment, self.state.current_node.get()),
            "whatToShow" => Ok(JsValue::Number(self.state.what_to_show as f64)),
            "filter" => Ok(JsValue::Null),
            "expandEntityReferences" => Ok(JsValue::Boolean(false)),

            "parentNode" => {
                let state = self.state.clone();
                Ok(JsValue::native_function("parentNode", move |_| {
                    treewalker_move(&state, TreeWalkerAction::Parent)
                }))
            }
            "firstChild" => {
                let state = self.state.clone();
                Ok(JsValue::native_function("firstChild", move |_| {
                    treewalker_move(&state, TreeWalkerAction::FirstChild)
                }))
            }
            "lastChild" => {
                let state = self.state.clone();
                Ok(JsValue::native_function("lastChild", move |_| {
                    treewalker_move(&state, TreeWalkerAction::LastChild)
                }))
            }
            "previousSibling" => {
                let state = self.state.clone();
                Ok(JsValue::native_function("previousSibling", move |_| {
                    treewalker_move(&state, TreeWalkerAction::PreviousSibling)
                }))
            }
            "nextSibling" => {
                let state = self.state.clone();
                Ok(JsValue::native_function("nextSibling", move |_| {
                    treewalker_move(&state, TreeWalkerAction::NextSibling)
                }))
            }
            "previousNode" => {
                let state = self.state.clone();
                Ok(JsValue::native_function("previousNode", move |_| {
                    treewalker_move(&state, TreeWalkerAction::PreviousNode)
                }))
            }
            "nextNode" => {
                let state = self.state.clone();
                Ok(JsValue::native_function("nextNode", move |_| {
                    treewalker_move(&state, TreeWalkerAction::NextNode)
                }))
            }
            _ => Ok(JsValue::Undefined),
        }
    }

    fn set(&self, property: &str, value: JsValue) -> Result<(), JsError> {
        if property != "currentNode" {
            return Err(JsError::Type(format!(
                "TreeWalker property '{property}' is read-only"
            )));
        }

        let id = node_id_from_value(&value, &self.state.environment)?;
        self.state.current_node.set(id);
        Ok(())
    }
}

#[derive(Debug)]
struct DocumentImplementationHost {
    environment: Weak<DomEnvironment>,
}

fn create_detached_document_environment(prototypes: DomInterfacePrototypes) -> Rc<DomEnvironment> {
    let (sender, receiver) = mpsc::channel();

    Rc::new(DomEnvironment {
        document: RefCell::new(Document::new()),
        nodes: RefCell::new(HashMap::new()),
        collections: RefCell::new(HashMap::new()),
        image_intrinsic_sizes: RefCell::new(HashMap::new()),
        canvas_contexts: RefCell::new(HashMap::new()),
        mutation_observers: RefCell::new(Vec::new()),
        interface_prototypes: RefCell::new(prototypes),
        events: Weak::new(),
        parser_input: RefCell::new(None),
        attempted_scripts: RefCell::new(HashSet::new()),
        dynamic_script_report: RefCell::new(ScriptExecutionReport::default()),
        script_source_diagnostics: RefCell::new(Vec::new()),
        deferred_scripts: RefCell::new(Vec::new()),
        resource_completion_sender: sender,
        resource_completion_receiver: RefCell::new(receiver),
        scripting_enabled: false,
        document_base_url: None,
        script_resource_loader: None,
        computed_style_resolver: None,
        import_map: RefCell::new(ImportMap::default()),
        resolved_module_set: Rc::new(RefCell::new(HashSet::new())),
    })
}

fn create_html_document(
    source_environment: &Rc<DomEnvironment>,
    title: &str,
) -> Result<JsValue, JsError> {
    let prototypes = source_environment
        .interface_prototypes
        .try_borrow()
        .map_err(|_| JsError::Type("DOM interface prototypes are already borrowed".into()))?
        .clone();

    let environment = create_detached_document_environment(prototypes);

    let root = {
        let mut document = environment
            .document
            .try_borrow_mut()
            .map_err(|_| JsError::Type("Detached document is already borrowed".into()))?;

        let root = document.root();
        let html = document.create_element("html", Vec::new());
        let head = document.create_element("head", Vec::new());
        let title_element = document.create_element("title", Vec::new());
        let body = document.create_element("body", Vec::new());

        if !title.is_empty() {
            let title_text = document.create_text(title);
            document
                .append_child(title_element, title_text)
                .map_err(dom_error)?;
        }

        document
            .append_child(head, title_element)
            .map_err(dom_error)?;
        document.append_child(html, head).map_err(dom_error)?;
        document.append_child(html, body).map_err(dom_error)?;
        document.append_child(root, html).map_err(dom_error)?;

        root
    };

    wrap_node(&environment, root)
}

impl HostObject for DocumentImplementationHost {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn get(&self, property: &str) -> Result<JsValue, JsError> {
        match property {
            "createHTMLDocument" => {
                let environment = self.environment.clone();
                Ok(JsValue::native_function(
                    "createHTMLDocument",
                    move |arguments| {
                        let environment = environment.upgrade().ok_or_else(|| {
                            JsError::Type("Document implementation is unavailable".into())
                        })?;
                        let title = arguments
                            .first()
                            .map(JsValue::to_js_string)
                            .unwrap_or_default();
                        create_html_document(&environment, &title)
                    },
                ))
            }
            "hasFeature" => Ok(JsValue::native_function("hasFeature", |_| {
                Ok(JsValue::Boolean(true))
            })),
            _ => Ok(JsValue::Undefined),
        }
    }

    fn set(&self, property: &str, _value: JsValue) -> Result<(), JsError> {
        Err(JsError::Type(format!(
            "Document implementation property '{property}' is read-only"
        )))
    }
}

impl HostObject for DomNode {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn prototype(&self) -> Option<JsValue> {
        if let Some(prototype) = self.prototype_override.try_borrow().ok()?.as_ref() {
            return prototype.clone();
        }

        let preferred = {
            let document = self.environment.document.try_borrow().ok()?;
            let node = document.get(self.id)?;

            match node.kind() {
                NodeKind::Document => "document",
                NodeKind::DocumentFragment => "document_fragment",
                NodeKind::DocumentType { .. } => "document_type",
                NodeKind::Text(_) => "text",
                NodeKind::Comment(_) => "comment",
                NodeKind::ProcessingInstruction { .. } => "processing_instruction",
                NodeKind::Element(element)
                    if element.namespace == ElementNamespace::Html
                        && element.tag_name.eq_ignore_ascii_case("img") =>
                {
                    "html_image_element"
                }
                NodeKind::Element(element) if element.namespace == ElementNamespace::Html => {
                    "html_element"
                }
                NodeKind::Element(element) if element.namespace == ElementNamespace::Svg => {
                    "svg_element"
                }
                NodeKind::Element(_) => "element",
            }
        };

        let prototypes = self.environment.interface_prototypes.try_borrow().ok()?;

        match preferred {
            "document" => prototypes
                .document
                .clone()
                .or_else(|| prototypes.node.clone()),
            "document_fragment" => prototypes
                .document_fragment
                .clone()
                .or_else(|| prototypes.node.clone()),
            "document_type" => prototypes
                .document_type
                .clone()
                .or_else(|| prototypes.node.clone()),
            "text" => prototypes
                .text
                .clone()
                .or_else(|| prototypes.character_data.clone())
                .or_else(|| prototypes.node.clone()),
            "comment" => prototypes
                .comment
                .clone()
                .or_else(|| prototypes.character_data.clone())
                .or_else(|| prototypes.node.clone()),
            "processing_instruction" => prototypes
                .processing_instruction
                .clone()
                .or_else(|| prototypes.character_data.clone())
                .or_else(|| prototypes.node.clone()),
            "svg_element" => prototypes
                .svg_element
                .clone()
                .or_else(|| prototypes.element.clone())
                .or_else(|| prototypes.node.clone()),
            "html_image_element" => prototypes
                .image
                .clone()
                .or_else(|| prototypes.html_image_element.clone())
                .or_else(|| prototypes.html_element.clone())
                .or_else(|| prototypes.element.clone())
                .or_else(|| prototypes.node.clone()),
            "html_element" => prototypes
                .html_element
                .clone()
                .or_else(|| prototypes.element.clone())
                .or_else(|| prototypes.node.clone()),
            "element" => prototypes
                .element
                .clone()
                .or_else(|| prototypes.node.clone()),
            _ => prototypes.node.clone(),
        }
    }

    fn set_prototype(&self, prototype: Option<JsValue>) -> Result<bool, JsError> {
        *self
            .prototype_override
            .try_borrow_mut()
            .map_err(|_| JsError::Type("DOM node prototype is already borrowed".into()))? =
            Some(prototype);
        Ok(true)
    }

    fn get(&self, property: &str) -> Result<JsValue, JsError> {
        if let Some(event_type) = event_handler_type(property) {
            let Some(events) = self.environment.events.upgrade() else {
                return Ok(JsValue::Null);
            };

            let handlers = events.event_handlers.try_borrow().map_err(|_| {
                JsError::Type("DOM event handler registry is already borrowed".into())
            })?;

            return Ok(handlers
                .get(&(self.id, event_type.to_owned()))
                .map(|handler| handler.callback.clone())
                .unwrap_or(JsValue::Null));
        }

        let (kind, parent, first_child, last_child) = {
            let document = borrow_document(&self.environment)?;
            let node = document
                .get(self.id)
                .ok_or_else(|| JsError::Type("DOM node is no longer valid".into()))?;

            (
                node.kind().clone(),
                node.parent(),
                node.children().first().copied(),
                node.children().last().copied(),
            )
        };

        match property {
            "nodeType" => Ok(JsValue::Number(node_type(&kind) as f64)),
            "nodeName" => Ok(JsValue::String(node_name(&kind))),
            "tagName" => match &kind {
                NodeKind::Element(_) => Ok(JsValue::String(node_name(&kind))),
                _ => Ok(JsValue::Undefined),
            },
            "localName" => match &kind {
                NodeKind::Element(element) => Ok(JsValue::String(element.tag_name.clone())),
                _ => Ok(JsValue::Null),
            },
            "namespaceURI" => match &kind {
                NodeKind::Element(element) => Ok(JsValue::String(
                    match element.namespace {
                        ElementNamespace::Html => "http://www.w3.org/1999/xhtml",
                        ElementNamespace::Svg => "http://www.w3.org/2000/svg",
                        ElementNamespace::MathMl => "http://www.w3.org/1998/Math/MathML",
                    }
                    .to_owned(),
                )),
                _ => Ok(JsValue::Null),
            },
            "nodeValue" | "data" => Ok(character_data_value(&kind)),
            "textContent" => node_text_content(&self.environment, self.id),

            "parentNode" => match parent {
                Some(id) => wrap_node(&self.environment, id),
                None => Ok(JsValue::Null),
            },
            "parentElement" => match parent_element_id(&self.environment, self.id)? {
                Some(id) => wrap_node(&self.environment, id),
                None => Ok(JsValue::Null),
            },
            "firstChild" => match first_child {
                Some(id) => wrap_node(&self.environment, id),
                None => Ok(JsValue::Null),
            },
            "lastChild" => match last_child {
                Some(id) => wrap_node(&self.environment, id),
                None => Ok(JsValue::Null),
            },
            "childNodes" => {
                wrap_collection(&self.environment, self.id, CollectionQuery::ChildNodes)
            }
            "children"
                if matches!(
                    &kind,
                    NodeKind::Document | NodeKind::DocumentFragment | NodeKind::Element(_)
                ) =>
            {
                wrap_collection(&self.environment, self.id, CollectionQuery::Children)
            }
            "nextSibling" => match sibling_id(&self.environment, self.id, true)? {
                Some(id) => wrap_node(&self.environment, id),
                None => Ok(JsValue::Null),
            },
            "previousSibling" => match sibling_id(&self.environment, self.id, false)? {
                Some(id) => wrap_node(&self.environment, id),
                None => Ok(JsValue::Null),
            },
            "ownerDocument" => {
                if matches!(&kind, NodeKind::Document) {
                    Ok(JsValue::Null)
                } else {
                    let root = borrow_document(&self.environment)?.root();
                    wrap_node(&self.environment, root)
                }
            }

            "implementation" if matches!(&kind, NodeKind::Document) => {
                Ok(JsValue::HostObject(Rc::new(DocumentImplementationHost {
                    environment: Rc::downgrade(&self.environment),
                })))
            }
            "activeElement" if matches!(&kind, NodeKind::Document) => {
                match borrow_document(&self.environment)?.active_element() {
                    Some(id) => wrap_node(&self.environment, id),
                    None => Ok(JsValue::Null),
                }
            }
            "documentElement" if matches!(&kind, NodeKind::Document) => {
                let document = borrow_document(&self.environment)?;
                let root = document
                    .get(self.id)
                    .ok_or_else(|| JsError::Type("Invalid document node".into()))?;

                let found = root.children().iter().copied().find(|child| {
                    document
                        .get(*child)
                        .and_then(|node| node.element())
                        .is_some_and(|element| {
                            element.namespace == ElementNamespace::Html
                                && element.tag_name.eq_ignore_ascii_case("html")
                        })
                });

                drop(document);
                match found {
                    Some(id) => wrap_node(&self.environment, id),
                    None => Ok(JsValue::Null),
                }
            }
            "body" | "head" if matches!(&kind, NodeKind::Document) => {
                match find_element_by_tag(&self.environment, self.id, property)? {
                    Some(id) => wrap_node(&self.environment, id),
                    None => Ok(JsValue::Null),
                }
            }

            "createTreeWalker" => {
                let environment = self.environment.clone();

                Ok(JsValue::native_function(
                    "createTreeWalker",
                    move |arguments| {
                        let root_value = required_argument(arguments, 0, "createTreeWalker")?;
                        let root = node_id_from_value(root_value, &environment)?;

                        let what_to_show = match arguments.get(1) {
                            None | Some(JsValue::Undefined) => u32::MAX,
                            Some(value) => {
                                let number = value.to_number();
                                if number.is_nan() || number <= 0.0 {
                                    0
                                } else if number >= u32::MAX as f64 {
                                    u32::MAX
                                } else {
                                    number.trunc() as u32
                                }
                            }
                        };

                        let walker = TreeWalkerHost {
                            state: Rc::new(TreeWalkerState {
                                environment: environment.clone(),
                                root,
                                current_node: Cell::new(root),
                                what_to_show,
                            }),
                        };

                        Ok(JsValue::HostObject(Rc::new(walker)))
                    },
                ))
            }

            "getElementsByTagName"
                if matches!(&kind, NodeKind::Document | NodeKind::Element(_)) =>
            {
                let environment = self.environment.clone();
                let root = self.id;
                Ok(JsValue::native_function(
                    "getElementsByTagName",
                    move |arguments| {
                        let tag_name = argument_string(arguments, 0, "getElementsByTagName")?;
                        wrap_collection(&environment, root, CollectionQuery::TagName(tag_name))
                    },
                ))
            }
            "getElementsByClassName"
                if matches!(&kind, NodeKind::Document | NodeKind::Element(_)) =>
            {
                let environment = self.environment.clone();
                let root = self.id;
                Ok(JsValue::native_function(
                    "getElementsByClassName",
                    move |arguments| {
                        let class_name = argument_string(arguments, 0, "getElementsByClassName")?;
                        wrap_collection(
                            &environment,
                            root,
                            CollectionQuery::ClassName(class_tokens(&class_name)),
                        )
                    },
                ))
            }

            "querySelector"
                if matches!(
                    &kind,
                    NodeKind::Document | NodeKind::DocumentFragment | NodeKind::Element(_)
                ) =>
            {
                let environment = self.environment.clone();
                let root = self.id;
                Ok(JsValue::native_function(
                    "querySelector",
                    move |arguments| {
                        let selector = argument_string(arguments, 0, "querySelector")?;
                        let nodes = query_selector_node_ids(&environment, root, &selector)?;
                        match nodes.first().copied() {
                            Some(id) => wrap_node(&environment, id),
                            None => Ok(JsValue::Null),
                        }
                    },
                ))
            }

            "querySelectorAll"
                if matches!(
                    &kind,
                    NodeKind::Document | NodeKind::DocumentFragment | NodeKind::Element(_)
                ) =>
            {
                let environment = self.environment.clone();
                let root = self.id;
                Ok(JsValue::native_function(
                    "querySelectorAll",
                    move |arguments| {
                        let selector = argument_string(arguments, 0, "querySelectorAll")?;
                        let nodes = query_selector_node_ids(&environment, root, &selector)?;
                        Ok(JsValue::HostObject(Rc::new(StaticDomNodeList {
                            environment: environment.clone(),
                            nodes,
                        })))
                    },
                ))
            }

            "width" | "height"
                if matches!(
                    &kind,
                    NodeKind::Element(element)
                        if element.namespace == ElementNamespace::Html
                            && element.tag_name.eq_ignore_ascii_case("canvas")
                ) =>
            {
                let default = if property == "width" { 300 } else { 150 };
                let value = read_attribute(&self.environment, self.id, property)?;
                Ok(JsValue::Number(canvas_dimension(value, default) as f64))
            }

            "getContext"
                if matches!(
                    &kind,
                    NodeKind::Element(element)
                        if element.namespace == ElementNamespace::Html
                            && element.tag_name.eq_ignore_ascii_case("canvas")
                ) =>
            {
                let environment = Rc::downgrade(&self.environment);
                let node_id = self.id;
                Ok(JsValue::native_function("getContext", move |arguments| {
                    let requested = arguments
                        .first()
                        .map(JsValue::to_js_string)
                        .unwrap_or_default();

                    if !requested.eq_ignore_ascii_case("2d") {
                        return Ok(JsValue::Null);
                    }

                    let environment = environment.upgrade().ok_or_else(|| {
                        JsError::Type("Canvas environment is no longer available".into())
                    })?;

                    let mut contexts = environment
                        .canvas_contexts
                        .try_borrow_mut()
                        .map_err(|_| JsError::Type("Canvas registry is already borrowed".into()))?;

                    if let Some(context) = contexts.get(&node_id) {
                        return Ok(JsValue::HostObject(context.clone()));
                    }

                    if contexts.len() >= MAX_CANVAS_CONTEXTS {
                        return Err(JsError::LimitExceeded("canvas context count"));
                    }

                    let (width, height) = canvas_dimensions(&environment, node_id)?;
                    let surface = CanvasSurface::new(width, height)?;
                    let used_pixels = canvas_total_pixels(&contexts)?;
                    let new_pixels = (width as usize)
                        .checked_mul(height as usize)
                        .ok_or(JsError::LimitExceeded("canvas pixel buffer"))?;

                    if used_pixels.saturating_add(new_pixels) > MAX_CANVAS_TOTAL_PIXELS {
                        return Err(JsError::LimitExceeded("total canvas pixel buffers"));
                    }

                    let context = Rc::new(Canvas2DContext {
                        environment: Rc::downgrade(&environment),
                        node_id,
                        surface: Rc::new(RefCell::new(surface)),
                        properties: RefCell::new(HashMap::new()),
                    });

                    contexts.insert(node_id, context.clone());
                    Ok(JsValue::HostObject(context))
                }))
            }

            "style" if matches!(&kind, NodeKind::Element(_)) => {
                let style = self.style_declaration()?;
                Ok(JsValue::HostObject(style))
            }

            "src" | "width" | "height" | "crossOrigin" | "naturalWidth" | "naturalHeight"
                if matches!(
                    &kind,
                    NodeKind::Element(element)
                        if element.namespace == ElementNamespace::Html
                            && element.tag_name.eq_ignore_ascii_case("img")
                ) =>
            {
                let attribute = match property {
                    "crossOrigin" => "crossorigin",
                    other => other,
                };
                let value = read_attribute(&self.environment, self.id, attribute)?;

                match property {
                    "width" | "height" => Ok(JsValue::Number(
                        value.and_then(|v| v.parse::<u32>().ok()).unwrap_or(0) as f64,
                    )),
                    "naturalWidth" => Ok(JsValue::Number(
                        self.environment
                            .image_intrinsic_sizes
                            .borrow()
                            .get(&self.id)
                            .map(|size| size.0)
                            .unwrap_or(0) as f64,
                    )),
                    "naturalHeight" => Ok(JsValue::Number(
                        self.environment
                            .image_intrinsic_sizes
                            .borrow()
                            .get(&self.id)
                            .map(|size| size.1)
                            .unwrap_or(0) as f64,
                    )),
                    "crossOrigin" => Ok(value.map(JsValue::String).unwrap_or(JsValue::Null)),
                    _ => Ok(JsValue::String(value.unwrap_or_default())),
                }
            }

            "value"
                if matches!(
                    &kind,
                    NodeKind::Element(element)
                        if element.namespace == ElementNamespace::Html
                            && element.tag_name.eq_ignore_ascii_case("input")
                ) =>
            {
                Ok(JsValue::String(
                    read_attribute(&self.environment, self.id, "value")?.unwrap_or_default(),
                ))
            }
            "value"
                if matches!(
                    &kind,
                    NodeKind::Element(element)
                        if element.namespace == ElementNamespace::Html
                            && element.tag_name.eq_ignore_ascii_case("textarea")
                ) =>
            {
                node_text_content(&self.environment, self.id)
            }

            "id" | "className" | "lang" if matches!(&kind, NodeKind::Element(_)) => {
                let name = match property {
                    "id" => "id",
                    "className" => "class",
                    _ => "lang",
                };
                Ok(JsValue::String(
                    read_attribute(&self.environment, self.id, name)?.unwrap_or_default(),
                ))
            }

            "open" if matches!(&kind, NodeKind::Document) => {
                let environment = self.environment.clone();

                Ok(JsValue::native_function("open", move |_| {
                    let parser_input = environment
                        .parser_input
                        .try_borrow()
                        .map_err(|_| JsError::Type("Parser input is already borrowed".into()))?
                        .clone()
                        .ok_or_else(|| {
                            JsError::Type(
                                "document.open() is only available during parser script execution"
                                    .into(),
                            )
                        })?;

                    // Keep the Document root stable, but detach its old children.
                    // Previously retained nodes remain valid detached DOM nodes.
                    let root = {
                        let mut document = borrow_document_mut(&environment)?;
                        let root = document.root();
                        let children = document
                            .get(root)
                            .map(|node| node.children().to_vec())
                            .unwrap_or_default();

                        for child in children {
                            document.remove_child(root, child).map_err(|error| {
                                JsError::Type(format!("document.open() failed: {error}"))
                            })?;
                        }

                        root
                    };

                    parser_input.open();
                    wrap_node(&environment, root)
                }))
            }
            "close" if matches!(&kind, NodeKind::Document) => {
                let environment = self.environment.clone();

                Ok(JsValue::native_function("close", move |_| {
                    let parser_input = environment
                        .parser_input
                        .try_borrow()
                        .map_err(|_| JsError::Type("Parser input is already borrowed".into()))?
                        .clone()
                        .ok_or_else(|| {
                            JsError::Type(
                                "document.close() is only available during parser script execution"
                                    .into(),
                            )
                        })?;

                    parser_input.close();
                    Ok(JsValue::Undefined)
                }))
            }
            "write" if matches!(&kind, NodeKind::Document) => {
                let environment = self.environment.clone();

                Ok(JsValue::native_function("write", move |arguments| {
                    let parser_input = environment
                        .parser_input
                        .try_borrow()
                        .map_err(|_| JsError::Type("Parser input is already borrowed".into()))?
                        .clone()
                        .ok_or_else(|| {
                            JsError::Type(
                                "document.write() is only available during parser script execution"
                                    .into(),
                            )
                        })?;

                    // document.write concatenates all supplied arguments.
                    let markup = arguments
                        .iter()
                        .map(JsValue::to_js_string)
                        .collect::<String>();

                    parser_input.insert(&markup);
                    Ok(JsValue::Undefined)
                }))
            }
            "createElement" if matches!(&kind, NodeKind::Document) => {
                let environment = self.environment.clone();
                Ok(JsValue::native_function(
                    "createElement",
                    move |arguments| {
                        let name = argument_string(arguments, 0, "createElement")?;
                        let mut document = borrow_document_mut(&environment)?;
                        let id = document.create_element(name.to_ascii_lowercase(), Vec::new());
                        drop(document);
                        wrap_node(&environment, id)
                    },
                ))
            }
            "createElementNS" if matches!(&kind, NodeKind::Document) => {
                let environment = self.environment.clone();
                Ok(JsValue::native_function(
                    "createElementNS",
                    move |arguments| {
                        let namespace_uri = arguments
                            .first()
                            .map(JsValue::to_js_string)
                            .unwrap_or_else(|| "undefined".to_owned());

                        let namespace = match namespace_uri.as_str() {
                            "http://www.w3.org/1999/xhtml" => ElementNamespace::Html,
                            "http://www.w3.org/2000/svg" => ElementNamespace::Svg,
                            "http://www.w3.org/1998/Math/MathML" => ElementNamespace::MathMl,
                            _ => {
                                return Err(JsError::Unsupported(format!(
                                    "createElementNS namespace '{namespace_uri}' is not supported"
                                )));
                            }
                        };

                        let qualified_name = argument_string(arguments, 1, "createElementNS")?;

                        let mut document = borrow_document_mut(&environment)?;
                        let id = document.create_element_in_namespace(
                            namespace,
                            qualified_name,
                            Vec::new(),
                        );
                        drop(document);

                        wrap_node(&environment, id)
                    },
                ))
            }
            "createTextNode" if matches!(&kind, NodeKind::Document) => {
                let environment = self.environment.clone();
                Ok(JsValue::native_function(
                    "createTextNode",
                    move |arguments| {
                        let text = argument_string(arguments, 0, "createTextNode")?;
                        let mut document = borrow_document_mut(&environment)?;
                        let id = document.create_text(text);
                        drop(document);
                        wrap_node(&environment, id)
                    },
                ))
            }
            "createComment" if matches!(&kind, NodeKind::Document) => {
                let environment = self.environment.clone();
                Ok(JsValue::native_function(
                    "createComment",
                    move |arguments| {
                        let text = argument_string(arguments, 0, "createComment")?;
                        let mut document = borrow_document_mut(&environment)?;
                        let id = document.create_comment(text);
                        drop(document);
                        wrap_node(&environment, id)
                    },
                ))
            }
            "createDocumentFragment" if matches!(&kind, NodeKind::Document) => {
                let environment = self.environment.clone();
                Ok(JsValue::native_function(
                    "createDocumentFragment",
                    move |_arguments| {
                        let mut document = borrow_document_mut(&environment)?;
                        let id = document.create_document_fragment();
                        drop(document);
                        wrap_node(&environment, id)
                    },
                ))
            }
            "createEvent" if matches!(&kind, NodeKind::Document) => {
                let environment = self.environment.clone();
                Ok(JsValue::native_function("createEvent", move |arguments| {
                    let interface = argument_string(arguments, 0, "createEvent")?;
                    if !interface.eq_ignore_ascii_case("Event")
                        && !interface.eq_ignore_ascii_case("Events")
                        && !interface.eq_ignore_ascii_case("MouseEvent")
                        && !interface.eq_ignore_ascii_case("CustomEvent")
                    {
                        return Err(JsError::Unsupported(format!(
                            "document.createEvent('{interface}') is not supported"
                        )));
                    }

                    let state = DomEventState {
                        event_type: String::new(),
                        bubbles: false,
                        cancelable: false,
                        default_prevented: false,
                        keyboard: None,
                        mouse: if interface.eq_ignore_ascii_case("MouseEvent") {
                            Some(MouseEventData {
                                client_x: 0.0,
                                client_y: 0.0,
                                button: 0,
                                buttons: 0,
                                shift_key: false,
                                ctrl_key: false,
                                alt_key: false,
                                meta_key: false,
                            })
                        } else {
                            None
                        },
                        detail: if interface.eq_ignore_ascii_case("CustomEvent") {
                            Some(JsValue::Null)
                        } else {
                            None
                        },
                        initialized: false,
                        dispatching: false,
                        target: None,
                        current_target: None,
                        event_phase: 0,
                        stop_propagation: false,
                        stop_immediate: false,
                    };

                    Ok(JsValue::HostObject(Rc::new(DomEvent {
                        environment: environment.clone(),
                        state: Rc::new(RefCell::new(state)),
                        prototype_override: RefCell::new(None),
                        properties: RefCell::new(HashMap::new()),
                        non_enumerable: RefCell::new(HashSet::new()),
                    })))
                }))
            }
            "getElementById" if matches!(&kind, NodeKind::Document) => {
                let environment = self.environment.clone();
                Ok(JsValue::native_function(
                    "getElementById",
                    move |arguments| {
                        let wanted = argument_string(arguments, 0, "getElementById")?;
                        match find_element_by_id(&environment, &wanted)? {
                            Some(id) => wrap_node(&environment, id),
                            None => Ok(JsValue::Null),
                        }
                    },
                ))
            }

            "addEventListener" => {
                let events = self.environment.events.clone();
                let target = self.id;
                Ok(JsValue::native_function(
                    "addEventListener",
                    move |arguments| {
                        let event_type = argument_string(arguments, 0, "addEventListener")?;
                        let callback = required_argument(arguments, 1, "addEventListener")?.clone();

                        if !matches!(&callback, JsValue::Function(_) | JsValue::NativeFunction(_)) {
                            return Err(JsError::Type(
                                "addEventListener requires a callable listener".into(),
                            ));
                        }

                        if event_type.is_empty() {
                            return Ok(JsValue::Undefined);
                        }

                        let (capture, once) = listener_options(arguments.get(2));
                        let events = events.upgrade().ok_or_else(|| {
                            JsError::Type("DOM event registry is unavailable".into())
                        })?;
                        let mut registry = events.listeners.try_borrow_mut().map_err(|_| {
                            JsError::Type("DOM event registry is already borrowed".into())
                        })?;

                        let listeners = registry.entry(target).or_default();
                        if listeners.iter().any(|listener| {
                            listener.event_type == event_type
                                && listener.capture == capture
                                && listener.callback == callback
                        }) {
                            return Ok(JsValue::Undefined);
                        }

                        if listeners.len() >= 10_000 {
                            return Err(JsError::LimitExceeded("event listeners per target"));
                        }

                        let id = events.next_listener_id.get();
                        let next_id = id
                            .checked_add(1)
                            .ok_or(JsError::LimitExceeded("event listener identifiers"))?;
                        events.next_listener_id.set(next_id);
                        listeners.push(DomEventListener {
                            id,
                            event_type,
                            callback,
                            capture,
                            once,
                        });

                        Ok(JsValue::Undefined)
                    },
                ))
            }
            "removeEventListener" => {
                let events = self.environment.events.clone();
                let target = self.id;
                Ok(JsValue::native_function(
                    "removeEventListener",
                    move |arguments| {
                        let event_type = argument_string(arguments, 0, "removeEventListener")?;
                        let callback =
                            required_argument(arguments, 1, "removeEventListener")?.clone();
                        let (capture, _) = listener_options(arguments.get(2));

                        let Some(events) = events.upgrade() else {
                            return Ok(JsValue::Undefined);
                        };
                        let mut registry = events.listeners.try_borrow_mut().map_err(|_| {
                            JsError::Type("DOM event registry is already borrowed".into())
                        })?;

                        let remove_entry = if let Some(listeners) = registry.get_mut(&target) {
                            listeners.retain(|listener| {
                                !(listener.event_type == event_type
                                    && listener.capture == capture
                                    && listener.callback == callback)
                            });
                            listeners.is_empty()
                        } else {
                            false
                        };

                        if remove_entry {
                            registry.remove(&target);
                        }

                        Ok(JsValue::Undefined)
                    },
                ))
            }
            "dispatchEvent" => {
                let environment = self.environment.clone();
                let events = self.environment.events.clone();
                let target = self.id;
                Ok(JsValue::native_function_with_context(
                    "dispatchEvent",
                    move |arguments, context| {
                        let event_value = required_argument(arguments, 0, "dispatchEvent")?.clone();
                        let JsValue::HostObject(host) = &event_value else {
                            return Err(JsError::Type(
                                "dispatchEvent requires an Event object".into(),
                            ));
                        };
                        let event = host
                            .as_any()
                            .downcast_ref::<DomEvent>()
                            .filter(|event| Rc::ptr_eq(&event.environment, &environment))
                            .ok_or_else(|| {
                                JsError::Type("Event belongs to a different DOM document".into())
                            })?;

                        let events = events.upgrade().ok_or_else(|| {
                            JsError::Type("DOM event registry is unavailable".into())
                        })?;

                        dispatch_dom_event(
                            &environment,
                            &events,
                            target,
                            event.state.clone(),
                            &event_value,
                            context,
                        )
                    },
                ))
            }
            "focus" if matches!(&kind, NodeKind::Element(_)) => {
                let environment = self.environment.clone();
                let events = self.environment.events.clone();
                let target = self.id;

                Ok(JsValue::native_function_with_context(
                    "focus",
                    move |_arguments, context| {
                        let events = events.upgrade().ok_or_else(|| {
                            JsError::Type("DOM event registry is unavailable".into())
                        })?;

                        focus_dom_element(&environment, &events, target, context)?;
                        Ok(JsValue::Undefined)
                    },
                ))
            }
            "blur" if matches!(&kind, NodeKind::Element(_)) => {
                let environment = self.environment.clone();
                let events = self.environment.events.clone();
                let target = self.id;

                Ok(JsValue::native_function_with_context(
                    "blur",
                    move |_arguments, context| {
                        let events = events.upgrade().ok_or_else(|| {
                            JsError::Type("DOM event registry is unavailable".into())
                        })?;

                        blur_dom_element(&environment, &events, target, context)?;
                        Ok(JsValue::Undefined)
                    },
                ))
            }
            "contains" => {
                let node = (*self).clone();
                Ok(JsValue::native_function("contains", move |arguments| {
                    let Some(candidate) = arguments.first() else {
                        return Ok(JsValue::Boolean(false));
                    };

                    if matches!(candidate, JsValue::Null | JsValue::Undefined) {
                        return Ok(JsValue::Boolean(false));
                    }

                    let candidate_id = node_id_from_value(candidate, &node.environment)?;
                    let document = borrow_document(&node.environment)?;
                    let mut current = Some(candidate_id);

                    while let Some(current_id) = current {
                        if current_id == node.id {
                            return Ok(JsValue::Boolean(true));
                        }

                        current = document
                            .get(current_id)
                            .and_then(|current_node| current_node.parent());
                    }

                    Ok(JsValue::Boolean(false))
                }))
            }
            "prepend"
                if matches!(
                    &kind,
                    NodeKind::Document | NodeKind::DocumentFragment | NodeKind::Element(_)
                ) =>
            {
                let parent = (*self).clone();

                Ok(JsValue::native_function_with_context(
                    "prepend",
                    move |arguments, context| {
                        prepend_dom_nodes(&parent.environment, parent.id, arguments, context)?;

                        Ok(JsValue::Undefined)
                    },
                ))
            }
            "insertAdjacentHTML" if matches!(&kind, NodeKind::Element(_)) => {
                let element = (*self).clone();

                Ok(JsValue::native_function(
                    "insertAdjacentHTML",
                    move |arguments| {
                        let position = argument_string(arguments, 0, "insertAdjacentHTML")?;
                        let markup = argument_string(arguments, 1, "insertAdjacentHTML")?;

                        insert_adjacent_html(&element.environment, element.id, &position, &markup)?;

                        Ok(JsValue::Undefined)
                    },
                ))
            }
            "appendChild" => {
                let parent = (*self).clone();
                Ok(JsValue::native_function_with_context(
                    "appendChild",
                    move |arguments, context| {
                        let child_value = required_argument(arguments, 0, "appendChild")?.clone();
                        let child_id = node_id_from_value(&child_value, &parent.environment)?;

                        let script_ids = {
                            let document = borrow_document(&parent.environment)?;
                            collect_html_script_nodes_in_subtree(&document, child_id)
                        };
                        let old_parent = {
                            let document = borrow_document(&parent.environment)?;
                            document.get(child_id).and_then(|node| node.parent())
                        };

                        {
                            let mut document = borrow_document_mut(&parent.environment)?;
                            document
                                .insert_node_before(parent.id, child_id, None)
                                .map_err(dom_error)?;
                        }

                        if let Some(old_parent) = old_parent {
                            queue_child_list_mutation(
                                &parent.environment,
                                old_parent,
                                Vec::new(),
                                vec![child_id],
                            );
                        }
                        queue_child_list_mutation(
                            &parent.environment,
                            parent.id,
                            vec![child_id],
                            Vec::new(),
                        );

                        execute_dynamic_scripts(&parent.environment, &script_ids, context)?;
                        Ok(child_value)
                    },
                ))
            }
            "removeChild" => {
                let parent = (*self).clone();
                Ok(JsValue::native_function("removeChild", move |arguments| {
                    let child_value = required_argument(arguments, 0, "removeChild")?.clone();
                    let child_id = node_id_from_value(&child_value, &parent.environment)?;
                    borrow_document_mut(&parent.environment)?
                        .remove_child(parent.id, child_id)
                        .map_err(dom_error)?;
                    queue_child_list_mutation(
                        &parent.environment,
                        parent.id,
                        Vec::new(),
                        vec![child_id],
                    );
                    Ok(child_value)
                }))
            }
            "insertBefore" => {
                let parent = (*self).clone();
                Ok(JsValue::native_function_with_context(
                    "insertBefore",
                    move |arguments, context| {
                        let child_value = required_argument(arguments, 0, "insertBefore")?.clone();
                        let child_id = node_id_from_value(&child_value, &parent.environment)?;
                        let before_id = match arguments.get(1) {
                            None | Some(JsValue::Null) | Some(JsValue::Undefined) => None,
                            Some(value) => Some(node_id_from_value(value, &parent.environment)?),
                        };

                        let script_ids = {
                            let document = borrow_document(&parent.environment)?;
                            collect_html_script_nodes_in_subtree(&document, child_id)
                        };
                        let old_parent = {
                            let document = borrow_document(&parent.environment)?;
                            document.get(child_id).and_then(|node| node.parent())
                        };
                        let is_noop = old_parent == Some(parent.id) && before_id == Some(child_id);

                        {
                            let mut document = borrow_document_mut(&parent.environment)?;
                            document
                                .insert_node_before(parent.id, child_id, before_id)
                                .map_err(dom_error)?;
                        }

                        if !is_noop {
                            if let Some(old_parent) = old_parent {
                                queue_child_list_mutation(
                                    &parent.environment,
                                    old_parent,
                                    Vec::new(),
                                    vec![child_id],
                                );
                            }
                            queue_child_list_mutation(
                                &parent.environment,
                                parent.id,
                                vec![child_id],
                                Vec::new(),
                            );
                        }

                        execute_dynamic_scripts(&parent.environment, &script_ids, context)?;
                        Ok(child_value)
                    },
                ))
            }
            "replaceChild" => {
                let parent = (*self).clone();
                Ok(JsValue::native_function_with_context(
                    "replaceChild",
                    move |arguments, context| {
                        let new_value = required_argument(arguments, 0, "replaceChild")?.clone();
                        let old_value = required_argument(arguments, 1, "replaceChild")?.clone();

                        let new_id = node_id_from_value(&new_value, &parent.environment)?;
                        let old_id = node_id_from_value(&old_value, &parent.environment)?;

                        let script_ids = {
                            let document = borrow_document(&parent.environment)?;
                            collect_html_script_nodes_in_subtree(&document, new_id)
                        };

                        {
                            let mut document = borrow_document_mut(&parent.environment)?;

                            // This validates that oldChild belongs to this parent.
                            // It is also a no-op when newChild and oldChild are identical.
                            document
                                .insert_node_before(parent.id, new_id, Some(old_id))
                                .map_err(dom_error)?;

                            if new_id != old_id {
                                document
                                    .remove_child(parent.id, old_id)
                                    .map_err(dom_error)?;
                            }
                        }

                        execute_dynamic_scripts(&parent.environment, &script_ids, context)?;
                        Ok(old_value)
                    },
                ))
            }

            "getAttribute" if matches!(&kind, NodeKind::Element(_)) => {
                let node = (*self).clone();
                Ok(JsValue::native_function("getAttribute", move |arguments| {
                    let name = argument_string(arguments, 0, "getAttribute")?;
                    let document = borrow_document(&node.environment)?;
                    let name = normalize_attribute_name(&document, node.id, &name)?;
                    let value = document
                        .get_attribute(node.id, &name)
                        .map_err(dom_error)?
                        .map(str::to_owned);
                    Ok(value.map(JsValue::String).unwrap_or(JsValue::Null))
                }))
            }
            "hasAttribute" if matches!(&kind, NodeKind::Element(_)) => {
                let node = (*self).clone();
                Ok(JsValue::native_function("hasAttribute", move |arguments| {
                    let name = argument_string(arguments, 0, "hasAttribute")?;
                    let document = borrow_document(&node.environment)?;
                    let name = normalize_attribute_name(&document, node.id, &name)?;
                    let exists = document
                        .get_attribute(node.id, &name)
                        .map_err(dom_error)?
                        .is_some();
                    Ok(JsValue::Boolean(exists))
                }))
            }
            "setAttribute" if matches!(&kind, NodeKind::Element(_)) => {
                let node = (*self).clone();
                Ok(JsValue::native_function("setAttribute", move |arguments| {
                    let name = argument_string(arguments, 0, "setAttribute")?;
                    let value = argument_string(arguments, 1, "setAttribute")?;
                    let mut document = borrow_document_mut(&node.environment)?;
                    let name = normalize_attribute_name(&document, node.id, &name)?;
                    let old_value = document
                        .get_attribute(node.id, &name)
                        .map_err(dom_error)?
                        .map(str::to_owned);
                    let changed_name = name.clone();
                    let changed_value = value.clone();
                    let is_image_src = name.eq_ignore_ascii_case("src")
                        && document
                            .get(node.id)
                            .and_then(|value| value.element())
                            .is_some_and(|element| {
                                element.namespace == ElementNamespace::Html
                                    && element.tag_name.eq_ignore_ascii_case("img")
                            });
                    let is_canvas_dimension = (name.eq_ignore_ascii_case("width")
                        || name.eq_ignore_ascii_case("height"))
                        && document
                            .get(node.id)
                            .and_then(|value| value.element())
                            .is_some_and(|element| {
                                element.namespace == ElementNamespace::Html
                                    && element.tag_name.eq_ignore_ascii_case("canvas")
                            });
                    document
                        .set_attribute(node.id, name, value)
                        .map_err(dom_error)?;
                    drop(document);
                    if old_value.as_deref() != Some(changed_value.as_str()) {
                        queue_attribute_mutation(
                            &node.environment,
                            node.id,
                            changed_name,
                            old_value.unwrap_or_default(),
                        );
                    }
                    if is_image_src {
                        node.environment
                            .image_intrinsic_sizes
                            .borrow_mut()
                            .remove(&node.id);
                    }
                    if is_canvas_dimension {
                        reset_canvas_surface(&node.environment, node.id)?;
                    }
                    Ok(JsValue::Undefined)
                }))
            }
            "removeAttribute" if matches!(&kind, NodeKind::Element(_)) => {
                let node = (*self).clone();
                Ok(JsValue::native_function(
                    "removeAttribute",
                    move |arguments| {
                        let name = argument_string(arguments, 0, "removeAttribute")?;
                        let mut document = borrow_document_mut(&node.environment)?;
                        let name = normalize_attribute_name(&document, node.id, &name)?;
                        let is_image_src = name.eq_ignore_ascii_case("src")
                            && document
                                .get(node.id)
                                .and_then(|value| value.element())
                                .is_some_and(|element| {
                                    element.namespace == ElementNamespace::Html
                                        && element.tag_name.eq_ignore_ascii_case("img")
                                });
                        let is_canvas_dimension = (name.eq_ignore_ascii_case("width")
                            || name.eq_ignore_ascii_case("height"))
                            && document
                                .get(node.id)
                                .and_then(|value| value.element())
                                .is_some_and(|element| {
                                    element.namespace == ElementNamespace::Html
                                        && element.tag_name.eq_ignore_ascii_case("canvas")
                                });
                        let removed_value = document
                            .remove_attribute(node.id, &name)
                            .map_err(dom_error)?;
                        drop(document);
                        if let Some(old_value) = removed_value {
                            queue_attribute_mutation(
                                &node.environment,
                                node.id,
                                name.clone(),
                                old_value,
                            );
                        }
                        if is_image_src {
                            node.environment
                                .image_intrinsic_sizes
                                .borrow_mut()
                                .remove(&node.id);
                        }
                        if is_canvas_dimension {
                            reset_canvas_surface(&node.environment, node.id)?;
                        }
                        Ok(JsValue::Undefined)
                    },
                ))
            }

            _ => Ok(self
                .properties
                .try_borrow()
                .map_err(|_| JsError::Type("DOM node properties are already borrowed".into()))?
                .properties
                .get(property)
                .cloned()
                .unwrap_or(JsValue::Undefined)),
        }
    }

    fn has_property(&self, property: &str) -> Result<bool, JsError> {
        let is_expando = {
            let properties = self
                .properties
                .try_borrow()
                .map_err(|_| JsError::Type("DOM node properties are already borrowed".into()))?;
            properties.properties.contains_key(property)
                || properties.accessors.contains_key(property)
        };

        if is_expando {
            return Ok(true);
        }

        Ok(!matches!(self.get(property)?, JsValue::Undefined))
    }

    fn delete(&self, property: &str) -> Result<bool, JsError> {
        if let Some(event_type) = event_handler_type(property) {
            if let Some(events) = self.environment.events.upgrade() {
                events
                    .event_handlers
                    .try_borrow_mut()
                    .map_err(|_| {
                        JsError::Type("DOM event handler registry is already borrowed".into())
                    })?
                    .remove(&(self.id, event_type.to_owned()));
            }
        }

        let mut properties = self
            .properties
            .try_borrow_mut()
            .map_err(|_| JsError::Type("DOM node properties are already borrowed".into()))?;
        properties.properties.remove(property);
        properties.accessors.remove(property);
        properties.non_enumerable.remove(property);
        Ok(true)
    }

    fn accessor_descriptor(
        &self,
        property: &str,
    ) -> Result<Option<katz_js::HostAccessorDescriptor>, JsError> {
        Ok(self
            .properties
            .try_borrow()
            .map_err(|_| JsError::Type("DOM node properties are already borrowed".into()))?
            .accessors
            .get(property)
            .cloned())
    }

    fn define_accessor(
        &self,
        property: &str,
        descriptor: katz_js::HostAccessorDescriptor,
    ) -> Result<bool, JsError> {
        let already_own = {
            let properties = self
                .properties
                .try_borrow()
                .map_err(|_| JsError::Type("DOM node properties are already borrowed".into()))?;
            properties.properties.contains_key(property)
                || properties.accessors.contains_key(property)
        };

        if !already_own && !matches!(self.get(property)?, JsValue::Undefined) {
            return Ok(false);
        }

        let mut properties = self
            .properties
            .try_borrow_mut()
            .map_err(|_| JsError::Type("DOM node properties are already borrowed".into()))?;

        if !already_own
            && properties.properties.len() + properties.accessors.len() >= MAX_DOM_NODE_PROPERTIES
        {
            return Err(JsError::LimitExceeded("DOM node properties"));
        }

        properties.properties.remove(property);
        properties.non_enumerable.remove(property);
        properties.accessors.insert(property.to_owned(), descriptor);
        Ok(true)
    }

    fn define_data_property(
        &self,
        property: &str,
        value: JsValue,
        enumerable: bool,
    ) -> Result<bool, JsError> {
        let already_own = {
            let properties = self
                .properties
                .try_borrow()
                .map_err(|_| JsError::Type("DOM node properties are already borrowed".into()))?;
            if properties.accessors.contains_key(property) {
                return Ok(false);
            }
            properties.properties.contains_key(property)
        };

        if !already_own && !matches!(self.get(property)?, JsValue::Undefined) {
            return Ok(false);
        }

        let mut properties = self
            .properties
            .try_borrow_mut()
            .map_err(|_| JsError::Type("DOM node properties are already borrowed".into()))?;

        if !already_own
            && properties.properties.len() + properties.accessors.len() >= MAX_DOM_NODE_PROPERTIES
        {
            return Err(JsError::LimitExceeded("DOM node properties"));
        }

        properties.properties.insert(property.to_owned(), value);
        if enumerable {
            properties.non_enumerable.remove(property);
        } else {
            properties.non_enumerable.insert(property.to_owned());
        }
        Ok(true)
    }

    fn own_property_keys(
        &self,
        include_non_enumerable: bool,
    ) -> Result<Option<Vec<String>>, JsError> {
        let properties = self
            .properties
            .try_borrow()
            .map_err(|_| JsError::Type("DOM node properties are already borrowed".into()))?;

        let mut keys = properties
            .properties
            .keys()
            .filter(|property| {
                include_non_enumerable || !properties.non_enumerable.contains(*property)
            })
            .cloned()
            .collect::<Vec<_>>();

        keys.extend(
            properties
                .accessors
                .iter()
                .filter(|(_, descriptor)| include_non_enumerable || descriptor.enumerable)
                .map(|(property, _)| property.clone()),
        );

        Ok(Some(keys))
    }

    fn set(&self, property: &str, value: JsValue) -> Result<(), JsError> {
        if let Some(event_type) = event_handler_type(property) {
            let events = self
                .environment
                .events
                .upgrade()
                .ok_or_else(|| JsError::Type("DOM event registry is unavailable".into()))?;
            let key = (self.id, event_type.to_owned());

            let mut handlers = events.event_handlers.try_borrow_mut().map_err(|_| {
                JsError::Type("DOM event handler registry is already borrowed".into())
            })?;

            match value {
                JsValue::Null | JsValue::Undefined => {
                    handlers.remove(&key);
                    Ok(())
                }
                callback @ (JsValue::Function(_) | JsValue::NativeFunction(_)) => {
                    // Replacing an existing handler preserves its registration order.
                    if let Some(handler) = handlers.get_mut(&key) {
                        handler.callback = callback;
                        return Ok(());
                    }

                    if handlers.len() >= 100_000 {
                        return Err(JsError::LimitExceeded("DOM event handlers"));
                    }

                    let id = events.next_listener_id.get();
                    let next_id = id
                        .checked_add(1)
                        .ok_or(JsError::LimitExceeded("event listener identifiers"))?;
                    events.next_listener_id.set(next_id);

                    handlers.insert(key, DomEventHandler { id, callback });
                    Ok(())
                }
                _ => Err(JsError::Type(
                    "DOM event handler must be callable or null".into(),
                )),
            }
        } else {
            match property {
                "style" => {
                    let is_element = {
                        let document = borrow_document(&self.environment)?;
                        document
                            .get(self.id)
                            .is_some_and(|node| matches!(node.kind(), NodeKind::Element(_)))
                    };

                    if is_element {
                        self.style_declaration()?.set_css_text(value.to_js_string())
                    } else {
                        set_dom_node_expando(self, property, value)
                    }
                }
                "naturalWidth" | "naturalHeight" => {
                    let is_image = {
                        let document = borrow_document(&self.environment)?;
                        document
                            .get(self.id)
                            .and_then(|node| node.element())
                            .is_some_and(|element| {
                                element.namespace == ElementNamespace::Html
                                    && element.tag_name.eq_ignore_ascii_case("img")
                            })
                    };

                    if is_image {
                        Err(JsError::Type(format!(
                            "{property} is a read-only image property"
                        )))
                    } else {
                        set_dom_node_expando(self, property, value)
                    }
                }
                "src" | "width" | "height" | "crossOrigin" => {
                    let (is_image, is_canvas) = {
                        let document = borrow_document(&self.environment)?;
                        let element = document.get(self.id).and_then(|node| node.element());

                        (
                            element.is_some_and(|element| {
                                element.namespace == ElementNamespace::Html
                                    && element.tag_name.eq_ignore_ascii_case("img")
                            }),
                            element.is_some_and(|element| {
                                element.namespace == ElementNamespace::Html
                                    && element.tag_name.eq_ignore_ascii_case("canvas")
                            }),
                        )
                    };

                    if is_canvas && matches!(property, "width" | "height") {
                        borrow_document_mut(&self.environment)?
                            .set_attribute(self.id, property, value.to_js_string())
                            .map_err(dom_error)?;
                        reset_canvas_surface(&self.environment, self.id)?;
                        return Ok(());
                    }

                    if !is_image {
                        return set_dom_node_expando(self, property, value);
                    }

                    let attribute = match property {
                        "crossOrigin" => "crossorigin",
                        other => other,
                    };

                    borrow_document_mut(&self.environment)?
                        .set_attribute(self.id, attribute, value.to_js_string())
                        .map_err(dom_error)?;

                    if property == "src" {
                        self.environment
                            .image_intrinsic_sizes
                            .borrow_mut()
                            .remove(&self.id);
                    }
                    Ok(())
                }
                "value" => {
                    let tag_name = {
                        let document = borrow_document(&self.environment)?;
                        document
                            .get(self.id)
                            .and_then(|node| node.element())
                            .filter(|element| element.namespace == ElementNamespace::Html)
                            .map(|element| element.tag_name.to_ascii_lowercase())
                    };

                    match tag_name.as_deref() {
                        Some("input") => borrow_document_mut(&self.environment)?
                            .set_attribute(self.id, "value", value.to_js_string())
                            .map_err(dom_error),
                        Some("textarea") => {
                            set_text_content(&self.environment, self.id, value.to_js_string())
                        }
                        _ => set_dom_node_expando(self, property, value),
                    }
                }
                "textContent" => set_text_content(&self.environment, self.id, value.to_js_string()),
                "nodeValue" | "data" => {
                    let data = value.to_js_string();
                    let kind = {
                        let document = borrow_document(&self.environment)?;
                        document
                            .get(self.id)
                            .ok_or_else(|| JsError::Type("Invalid DOM node".into()))?
                            .kind()
                            .clone()
                    };

                    if matches!(
                        &kind,
                        NodeKind::Text(_)
                            | NodeKind::Comment(_)
                            | NodeKind::ProcessingInstruction { .. }
                    ) {
                        borrow_document_mut(&self.environment)?
                            .set_character_data(self.id, data)
                            .map_err(dom_error)
                    } else if property == "nodeValue" {
                        Ok(())
                    } else {
                        Err(JsError::Type(
                            "The data property requires CharacterData".into(),
                        ))
                    }
                }
                "id" | "className" | "lang" => {
                    let is_element = {
                        let document = borrow_document(&self.environment)?;
                        document
                            .get(self.id)
                            .is_some_and(|node| matches!(node.kind(), NodeKind::Element(_)))
                    };

                    if !is_element {
                        return set_dom_node_expando(self, property, value);
                    }

                    let name = match property {
                        "id" => "id",
                        "className" => "class",
                        _ => "lang",
                    };
                    let mut document = borrow_document_mut(&self.environment)?;
                    let name = normalize_attribute_name(&document, self.id, name)?;
                    document
                        .set_attribute(self.id, name, value.to_js_string())
                        .map_err(dom_error)
                }
                _ => set_dom_node_expando(self, property, value),
            }
        }
    }
}

impl DomStyleDeclaration {
    fn environment(&self) -> Result<Rc<DomEnvironment>, JsError> {
        self.environment
            .upgrade()
            .ok_or_else(|| JsError::Type("DOM style environment is no longer available".into()))
    }

    fn entries(&self) -> Result<Vec<CssStyleEntry>, JsError> {
        let environment = self.environment()?;
        let text = read_attribute(&environment, self.node_id, "style")?.unwrap_or_default();
        Ok(parse_css_style_text(&text))
    }

    fn css_text(&self) -> Result<String, JsError> {
        Ok(serialize_css_style_entries(&self.entries()?))
    }

    fn set_css_text(&self, text: String) -> Result<(), JsError> {
        if text.len() > 1_048_576 {
            return Err(JsError::LimitExceeded("inline style text"));
        }

        let entries = parse_css_style_text(&text);
        self.write_entries(&entries)
    }

    fn write_entries(&self, entries: &[CssStyleEntry]) -> Result<(), JsError> {
        let environment = self.environment()?;
        let text = serialize_css_style_entries(entries);
        let mut document = borrow_document_mut(&environment)?;

        if text.is_empty() {
            document
                .remove_attribute(self.node_id, "style")
                .map_err(dom_error)?;
        } else {
            document
                .set_attribute(self.node_id, "style", text)
                .map_err(dom_error)?;
        }

        Ok(())
    }

    fn property_value(&self, name: &str) -> Result<String, JsError> {
        let name = normalize_css_property_name(name);
        Ok(self
            .entries()?
            .into_iter()
            .find(|entry| entry.name == name)
            .map(|entry| entry.value)
            .unwrap_or_default())
    }

    fn property_priority(&self, name: &str) -> Result<String, JsError> {
        let name = normalize_css_property_name(name);
        Ok(
            if self
                .entries()?
                .into_iter()
                .find(|entry| entry.name == name)
                .is_some_and(|entry| entry.important)
            {
                "important".to_owned()
            } else {
                String::new()
            },
        )
    }

    fn set_css_property(&self, name: &str, value: &str, priority: &str) -> Result<(), JsError> {
        let name = normalize_css_property_name(name);
        if !valid_css_property_name(&name) {
            return Ok(());
        }

        let mut entries = self.entries()?;
        if value.trim().is_empty() {
            entries.retain(|entry| entry.name != name);
            return self.write_entries(&entries);
        }

        let priority = priority.trim();
        if !priority.is_empty() && !priority.eq_ignore_ascii_case("important") {
            return Ok(());
        }

        let entry = CssStyleEntry {
            name: name.clone(),
            value: value.trim().to_owned(),
            important: priority.eq_ignore_ascii_case("important"),
        };

        if let Some(existing) = entries.iter_mut().find(|entry| entry.name == name) {
            *existing = entry;
        } else {
            if entries.len() >= 4096 {
                return Err(JsError::LimitExceeded("inline style declarations"));
            }
            entries.push(entry);
        }

        self.write_entries(&entries)
    }

    fn remove_css_property(&self, name: &str) -> Result<String, JsError> {
        let name = normalize_css_property_name(name);
        let mut entries = self.entries()?;
        let previous = entries
            .iter()
            .find(|entry| entry.name == name)
            .map(|entry| entry.value.clone())
            .unwrap_or_default();

        entries.retain(|entry| entry.name != name);
        self.write_entries(&entries)?;
        Ok(previous)
    }
}

#[derive(Clone, Debug)]
struct DomComputedStyleDeclaration {
    environment: Weak<DomEnvironment>,
    node_id: NodeId,
    resolver: Option<Rc<dyn ComputedStyleResolver>>,
}

impl DomComputedStyleDeclaration {
    fn entries(&self) -> Result<Vec<CssStyleEntry>, JsError> {
        let environment = self
            .environment
            .upgrade()
            .ok_or_else(|| JsError::Type("Computed style environment is unavailable".into()))?;

        if let Some(resolver) = &self.resolver {
            let document = borrow_document(&environment)?;
            return Ok(resolver
                .resolve(&document, self.node_id)?
                .into_iter()
                .map(|(name, value)| CssStyleEntry {
                    name,
                    value,
                    important: false,
                })
                .collect());
        }

        // A core-only runtime has no CSS engine; expose inline values as a
        // limited fallback. Browser sessions install the actual CSS resolver.
        let text = read_attribute(&environment, self.node_id, "style")?.unwrap_or_default();
        Ok(parse_css_style_text(&text))
    }

    fn property_value(&self, name: &str) -> Result<String, JsError> {
        let name = normalize_css_property_name(name);
        Ok(self
            .entries()?
            .into_iter()
            .find(|entry| entry.name == name)
            .map(|entry| entry.value)
            .unwrap_or_default())
    }

    fn readonly_error(property: &str) -> JsError {
        JsError::Type(format!("Computed style property '{property}' is read-only"))
    }
}

impl HostObject for DomComputedStyleDeclaration {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn get(&self, property: &str) -> Result<JsValue, JsError> {
        match property {
            "cssText" => {
                return Ok(JsValue::String(serialize_css_style_entries(
                    &self.entries()?,
                )));
            }
            "length" => return Ok(JsValue::Number(self.entries()?.len() as f64)),
            "parentRule" => return Ok(JsValue::Null),
            "getPropertyValue" => {
                let style = self.clone();
                return Ok(JsValue::native_function(
                    "getPropertyValue",
                    move |arguments| {
                        let name = arguments
                            .first()
                            .map(JsValue::to_js_string)
                            .unwrap_or_else(|| "undefined".to_owned());
                        Ok(JsValue::String(style.property_value(&name)?))
                    },
                ));
            }
            "getPropertyPriority" => {
                return Ok(JsValue::native_function(
                    "getPropertyPriority",
                    move |_arguments| Ok(JsValue::String(String::new())),
                ));
            }
            "setProperty" => {
                return Ok(JsValue::native_function("setProperty", move |_arguments| {
                    Err(Self::readonly_error("setProperty"))
                }));
            }
            "removeProperty" => {
                return Ok(JsValue::native_function(
                    "removeProperty",
                    move |_arguments| Err(Self::readonly_error("removeProperty")),
                ));
            }
            "item" => {
                let style = self.clone();
                return Ok(JsValue::native_function("item", move |arguments| {
                    let index = arguments
                        .first()
                        .map(JsValue::to_js_string)
                        .and_then(|value| value.parse::<usize>().ok());
                    let value = index
                        .and_then(|index| {
                            style.entries().ok().and_then(|entries| {
                                entries.get(index).map(|entry| entry.name.clone())
                            })
                        })
                        .unwrap_or_default();
                    Ok(JsValue::String(value))
                }));
            }
            _ => {}
        }

        if let Ok(index) = property.parse::<usize>() {
            return Ok(self
                .entries()?
                .get(index)
                .map(|entry| JsValue::String(entry.name.clone()))
                .unwrap_or(JsValue::Undefined));
        }

        let name = normalize_css_property_name(property);
        let entries = self.entries()?;
        if is_supported_css_property(&name) || entries.iter().any(|entry| entry.name == name) {
            return Ok(JsValue::String(
                entries
                    .into_iter()
                    .find(|entry| entry.name == name)
                    .map(|entry| entry.value)
                    .unwrap_or_default(),
            ));
        }

        Ok(JsValue::Undefined)
    }

    fn set(&self, property: &str, _value: JsValue) -> Result<(), JsError> {
        Err(Self::readonly_error(property))
    }

    fn delete(&self, _property: &str) -> Result<bool, JsError> {
        Ok(false)
    }

    fn has_property(&self, property: &str) -> Result<bool, JsError> {
        if matches!(
            property,
            "cssText"
                | "length"
                | "parentRule"
                | "getPropertyValue"
                | "getPropertyPriority"
                | "setProperty"
                | "removeProperty"
                | "item"
        ) {
            return Ok(true);
        }

        if let Ok(index) = property.parse::<usize>() {
            return Ok(index < self.entries()?.len());
        }

        let name = normalize_css_property_name(property);
        Ok(is_supported_css_property(&name)
            || self.entries()?.iter().any(|entry| entry.name == name))
    }

    fn own_property_keys(
        &self,
        include_non_enumerable: bool,
    ) -> Result<Option<Vec<String>>, JsError> {
        let mut keys = self
            .entries()?
            .into_iter()
            .map(|entry| entry.name)
            .collect::<Vec<_>>();

        if include_non_enumerable {
            keys.extend([
                "cssText".to_owned(),
                "length".to_owned(),
                "parentRule".to_owned(),
                "getPropertyValue".to_owned(),
                "getPropertyPriority".to_owned(),
                "setProperty".to_owned(),
                "removeProperty".to_owned(),
                "item".to_owned(),
            ]);
        }

        keys.sort();
        keys.dedup();
        Ok(Some(keys))
    }
}

impl HostObject for DomStyleDeclaration {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn get(&self, property: &str) -> Result<JsValue, JsError> {
        match property {
            "cssText" => return Ok(JsValue::String(self.css_text()?)),
            "length" => return Ok(JsValue::Number(self.entries()?.len() as f64)),
            "parentRule" => return Ok(JsValue::Null),
            "setProperty" => {
                let style = self.clone();
                return Ok(JsValue::native_function("setProperty", move |arguments| {
                    let name = arguments
                        .first()
                        .map(JsValue::to_js_string)
                        .unwrap_or_else(|| "undefined".to_owned());
                    let value = arguments
                        .get(1)
                        .map(JsValue::to_js_string)
                        .unwrap_or_else(|| "undefined".to_owned());
                    let priority = arguments
                        .get(2)
                        .map(JsValue::to_js_string)
                        .unwrap_or_default();

                    style.set_css_property(&name, &value, &priority)?;
                    Ok(JsValue::Undefined)
                }));
            }
            "getPropertyValue" => {
                let style = self.clone();
                return Ok(JsValue::native_function(
                    "getPropertyValue",
                    move |arguments| {
                        let name = arguments
                            .first()
                            .map(JsValue::to_js_string)
                            .unwrap_or_else(|| "undefined".to_owned());
                        Ok(JsValue::String(style.property_value(&name)?))
                    },
                ));
            }
            "getPropertyPriority" => {
                let style = self.clone();
                return Ok(JsValue::native_function(
                    "getPropertyPriority",
                    move |arguments| {
                        let name = arguments
                            .first()
                            .map(JsValue::to_js_string)
                            .unwrap_or_else(|| "undefined".to_owned());
                        Ok(JsValue::String(style.property_priority(&name)?))
                    },
                ));
            }
            "removeProperty" => {
                let style = self.clone();
                return Ok(JsValue::native_function(
                    "removeProperty",
                    move |arguments| {
                        let name = arguments
                            .first()
                            .map(JsValue::to_js_string)
                            .unwrap_or_else(|| "undefined".to_owned());
                        Ok(JsValue::String(style.remove_css_property(&name)?))
                    },
                ));
            }
            "item" => {
                let style = self.clone();
                return Ok(JsValue::native_function("item", move |arguments| {
                    let raw_index = arguments
                        .first()
                        .map(JsValue::to_js_string)
                        .unwrap_or_default();
                    let index = raw_index.parse::<usize>().ok();
                    let value = match index {
                        Some(index) => style
                            .entries()?
                            .get(index)
                            .map(|entry| entry.name.clone())
                            .unwrap_or_default(),
                        None => String::new(),
                    };
                    Ok(JsValue::String(value))
                }));
            }
            _ => {}
        }

        if let Ok(index) = property.parse::<usize>() {
            return Ok(self
                .entries()?
                .get(index)
                .map(|entry| JsValue::String(entry.name.clone()))
                .unwrap_or(JsValue::Undefined));
        }

        let name = normalize_css_property_name(property);
        let entries = self.entries()?;
        if is_supported_css_property(&name) || entries.iter().any(|entry| entry.name == name) {
            return Ok(JsValue::String(
                entries
                    .into_iter()
                    .find(|entry| entry.name == name)
                    .map(|entry| entry.value)
                    .unwrap_or_default(),
            ));
        }

        Ok(self
            .expandos
            .try_borrow()
            .map_err(|_| JsError::Type("DOM style expandos are already borrowed".into()))?
            .get(property)
            .cloned()
            .unwrap_or(JsValue::Undefined))
    }

    fn set(&self, property: &str, value: JsValue) -> Result<(), JsError> {
        if property == "cssText" {
            return self.set_css_text(value.to_js_string());
        }

        let name = normalize_css_property_name(property);
        let is_css_property = is_supported_css_property(&name)
            || valid_css_property_name(&name) && name.starts_with("--")
            || self.entries()?.iter().any(|entry| entry.name == name);

        if is_css_property {
            return self.set_css_property(&name, &value.to_js_string(), "");
        }

        self.expandos
            .try_borrow_mut()
            .map_err(|_| JsError::Type("DOM style expandos are already borrowed".into()))?
            .insert(property.to_owned(), value);
        Ok(())
    }

    fn delete(&self, property: &str) -> Result<bool, JsError> {
        let name = normalize_css_property_name(property);
        if is_supported_css_property(&name) {
            return Ok(false);
        }

        Ok(self
            .expandos
            .try_borrow_mut()
            .map_err(|_| JsError::Type("DOM style expandos are already borrowed".into()))?
            .remove(property)
            .is_some())
    }

    fn has_property(&self, property: &str) -> Result<bool, JsError> {
        match property {
            "cssText"
            | "length"
            | "parentRule"
            | "setProperty"
            | "getPropertyValue"
            | "getPropertyPriority"
            | "removeProperty"
            | "item" => {
                return Ok(true);
            }
            _ => {}
        }

        if let Ok(index) = property.parse::<usize>() {
            return Ok(index < self.entries()?.len());
        }

        let name = normalize_css_property_name(property);
        if is_supported_css_property(&name)
            || self.entries()?.iter().any(|entry| entry.name == name)
        {
            return Ok(true);
        }

        Ok(self
            .expandos
            .try_borrow()
            .map_err(|_| JsError::Type("DOM style expandos are already borrowed".into()))?
            .contains_key(property))
    }

    fn own_property_keys(
        &self,
        include_non_enumerable: bool,
    ) -> Result<Option<Vec<String>>, JsError> {
        let mut keys = self
            .entries()?
            .iter()
            .map(|entry| entry.name.clone())
            .collect::<Vec<_>>();

        if include_non_enumerable {
            keys.extend([
                "cssText".to_owned(),
                "length".to_owned(),
                "parentRule".to_owned(),
                "setProperty".to_owned(),
                "getPropertyValue".to_owned(),
                "getPropertyPriority".to_owned(),
                "removeProperty".to_owned(),
                "item".to_owned(),
            ]);
        }

        keys.extend(
            self.expandos
                .try_borrow()
                .map_err(|_| JsError::Type("DOM style expandos are already borrowed".into()))?
                .keys()
                .cloned(),
        );
        keys.sort();
        keys.dedup();
        Ok(Some(keys))
    }
}

fn parse_css_style_text(text: &str) -> Vec<CssStyleEntry> {
    let mut entries: Vec<CssStyleEntry> = Vec::new();

    for declaration in text.split(';') {
        let Some((raw_name, raw_value)) = declaration.split_once(':') else {
            continue;
        };

        let name = normalize_css_property_name(raw_name);
        if !valid_css_property_name(&name) {
            continue;
        }

        let mut value = raw_value.trim().to_owned();
        if value.is_empty() {
            continue;
        }

        let important = value
            .to_ascii_lowercase()
            .trim_end()
            .ends_with("!important");

        if important {
            if let Some(position) = value.to_ascii_lowercase().rfind("!important") {
                value = value[..position].trim_end().to_owned();
            }
        }

        let entry = CssStyleEntry {
            name: name.clone(),
            value,
            important,
        };

        if let Some(existing) = entries.iter_mut().find(|entry| entry.name == name) {
            *existing = entry;
        } else if entries.len() < 4096 {
            entries.push(entry);
        }
    }

    entries
}

fn serialize_css_style_entries(entries: &[CssStyleEntry]) -> String {
    entries
        .iter()
        .map(|entry| {
            format!(
                "{}: {}{};",
                entry.name,
                entry.value,
                if entry.important { " !important" } else { "" }
            )
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn valid_css_property_name(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }

    if name.starts_with("--") {
        return name.len() > 2
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'));
    }

    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };

    (first.is_ascii_alphabetic() || first == b'-' || first == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn normalize_css_property_name(name: &str) -> String {
    let name = name.trim();
    if name.starts_with("--") {
        return name.to_owned();
    }

    if name == "cssFloat" {
        return "float".to_owned();
    }

    let mut normalized = String::with_capacity(name.len() + 4);
    for character in name.chars() {
        if character.is_ascii_uppercase() {
            normalized.push('-');
            normalized.push(character.to_ascii_lowercase());
        } else {
            normalized.push(character.to_ascii_lowercase());
        }
    }

    if normalized.starts_with("webkit-")
        || normalized.starts_with("moz-")
        || normalized.starts_with("ms-")
        || normalized.starts_with("o-")
    {
        normalized.insert(0, '-');
    }

    normalized
}

fn is_supported_css_property(name: &str) -> bool {
    matches!(
        name,
        "color"
            | "background"
            | "background-color"
            | "background-image"
            | "background-position"
            | "background-repeat"
            | "background-size"
            | "border"
            | "border-color"
            | "border-width"
            | "border-style"
            | "border-radius"
            | "border-top"
            | "border-right"
            | "border-bottom"
            | "border-left"
            | "border-collapse"
            | "border-spacing"
            | "display"
            | "position"
            | "top"
            | "right"
            | "bottom"
            | "left"
            | "inset"
            | "z-index"
            | "float"
            | "clear"
            | "overflow"
            | "overflow-x"
            | "overflow-y"
            | "visibility"
            | "opacity"
            | "width"
            | "height"
            | "min-width"
            | "min-height"
            | "max-width"
            | "max-height"
            | "box-sizing"
            | "margin"
            | "margin-top"
            | "margin-right"
            | "margin-bottom"
            | "margin-left"
            | "padding"
            | "padding-top"
            | "padding-right"
            | "padding-bottom"
            | "padding-left"
            | "font"
            | "font-family"
            | "font-size"
            | "font-style"
            | "font-weight"
            | "font-variant"
            | "line-height"
            | "letter-spacing"
            | "word-spacing"
            | "text-align"
            | "text-decoration"
            | "text-transform"
            | "text-indent"
            | "text-overflow"
            | "white-space"
            | "vertical-align"
            | "direction"
            | "writing-mode"
            | "flex"
            | "flex-basis"
            | "flex-direction"
            | "flex-flow"
            | "flex-grow"
            | "flex-shrink"
            | "flex-wrap"
            | "align-content"
            | "align-items"
            | "align-self"
            | "justify-content"
            | "order"
            | "gap"
            | "row-gap"
            | "column-gap"
            | "grid"
            | "grid-area"
            | "grid-template"
            | "grid-template-columns"
            | "grid-template-rows"
            | "grid-column"
            | "grid-row"
            | "transform"
            | "transform-origin"
            | "transform-style"
            | "transition"
            | "transition-delay"
            | "transition-duration"
            | "transition-property"
            | "transition-timing-function"
            | "animation"
            | "animation-delay"
            | "animation-duration"
            | "animation-name"
            | "animation-timing-function"
            | "animation-iteration-count"
            | "animation-direction"
            | "animation-fill-mode"
            | "animation-play-state"
            | "cursor"
            | "pointer-events"
            | "user-select"
            | "appearance"
            | "outline"
            | "outline-color"
            | "outline-style"
            | "outline-width"
            | "box-shadow"
            | "text-shadow"
            | "content"
            | "list-style"
            | "list-style-type"
            | "object-fit"
            | "object-position"
            | "aspect-ratio"
            | "clip"
            | "clip-path"
            | "filter"
            | "backdrop-filter"
            | "fill"
            | "stroke"
            | "stroke-width"
            | "white-space-collapse"
            | "word-break"
            | "overflow-wrap"
            | "text-wrap"
            | "contain"
            | "isolation"
            | "mix-blend-mode"
            | "will-change"
            | "touch-action"
            | "resize"
            | "scroll-behavior"
            | "scroll-snap-type"
            | "scroll-snap-align"
            | "table-layout"
            | "border-block"
            | "border-inline"
            | "inset-block"
            | "inset-inline"
            | "-webkit-transform"
            | "-webkit-transition"
            | "-webkit-appearance"
            | "-webkit-user-select"
            | "-webkit-box-sizing"
            | "-webkit-backdrop-filter"
            | "-moz-transform"
            | "-moz-transition"
            | "-ms-transform"
            | "-ms-transition"
            | "-o-transform"
            | "-o-transition"
    )
}

fn canvas_dimension(value: Option<String>, default: u32) -> u32 {
    value
        .and_then(|value| value.trim().parse::<u32>().ok())
        .unwrap_or(default)
}

fn canvas_dimensions(
    environment: &Rc<DomEnvironment>,
    node_id: NodeId,
) -> Result<(u32, u32), JsError> {
    let width = canvas_dimension(read_attribute(environment, node_id, "width")?, 300);
    let height = canvas_dimension(read_attribute(environment, node_id, "height")?, 150);
    Ok((width, height))
}

fn canvas_total_pixels(contexts: &HashMap<NodeId, Rc<Canvas2DContext>>) -> Result<usize, JsError> {
    contexts.values().try_fold(0usize, |total, context| {
        let surface = context
            .surface
            .try_borrow()
            .map_err(|_| JsError::Type("Canvas surface is already borrowed".into()))?;
        let pixels = surface.rgba.len() / 4;
        total
            .checked_add(pixels)
            .ok_or(JsError::LimitExceeded("total canvas pixel buffers"))
    })
}

fn reset_canvas_surface(environment: &Rc<DomEnvironment>, node_id: NodeId) -> Result<(), JsError> {
    let (width, height) = canvas_dimensions(environment, node_id)?;
    let contexts = environment
        .canvas_contexts
        .try_borrow()
        .map_err(|_| JsError::Type("Canvas registry is already borrowed".into()))?;

    let Some(context) = contexts.get(&node_id).cloned() else {
        return Ok(());
    };

    let pixels = (width as usize)
        .checked_mul(height as usize)
        .ok_or(JsError::LimitExceeded("canvas pixel buffer"))?;
    let used_elsewhere = contexts.iter().filter(|(id, _)| **id != node_id).try_fold(
        0usize,
        |total, (_, other)| {
            let surface = other
                .surface
                .try_borrow()
                .map_err(|_| JsError::Type("Canvas surface is already borrowed".into()))?;
            total
                .checked_add(surface.rgba.len() / 4)
                .ok_or(JsError::LimitExceeded("total canvas pixel buffers"))
        },
    )?;

    if used_elsewhere.saturating_add(pixels) > MAX_CANVAS_TOTAL_PIXELS {
        return Err(JsError::LimitExceeded("total canvas pixel buffers"));
    }

    let replacement = CanvasSurface::new(width, height)?;
    let mut surface = context
        .surface
        .try_borrow_mut()
        .map_err(|_| JsError::Type("Canvas surface is already borrowed".into()))?;
    *surface = replacement;
    Ok(())
}

fn canvas_argument_number(arguments: &[JsValue], index: usize) -> f64 {
    match arguments.get(index) {
        Some(JsValue::Number(value)) => *value,
        Some(JsValue::Null) => 0.0,
        Some(JsValue::Boolean(value)) => f64::from(*value),
        Some(JsValue::String(value)) => {
            if value.trim().is_empty() {
                0.0
            } else {
                value.trim().parse::<f64>().unwrap_or(f64::NAN)
            }
        }
        _ => f64::NAN,
    }
}

fn parse_canvas_color(value: &str) -> Option<[u8; 4]> {
    let value = value.trim().to_ascii_lowercase();

    let named = match value.as_str() {
        "black" => Some([0, 0, 0, 255]),
        "white" => Some([255, 255, 255, 255]),
        "red" => Some([255, 0, 0, 255]),
        "green" => Some([0, 128, 0, 255]),
        "blue" => Some([0, 0, 255, 255]),
        "yellow" => Some([255, 255, 0, 255]),
        "orange" => Some([255, 165, 0, 255]),
        "gray" | "grey" => Some([128, 128, 128, 255]),
        "transparent" => Some([0, 0, 0, 0]),
        _ => None,
    };
    if named.is_some() {
        return named;
    }

    if let Some(hex) = value.strip_prefix('#') {
        let nibble = |byte: u8| (byte as char).to_digit(16).map(|v| v as u8);
        let pair = |a: u8, b: u8| nibble(a)?.checked_mul(16)?.checked_add(nibble(b)?);

        let bytes = hex.as_bytes();
        return match bytes.len() {
            3 | 4 => {
                let mut color = [0u8, 0, 0, 255];
                for index in 0..bytes.len() {
                    let channel = nibble(bytes[index])?;
                    color[index] = channel * 17;
                }
                Some(color)
            }
            6 | 8 => {
                let mut color = [0u8, 0, 0, 255];
                for index in 0..(bytes.len() / 2) {
                    color[index] = pair(bytes[index * 2], bytes[index * 2 + 1])?;
                }
                Some(color)
            }
            _ => None,
        };
    }

    let (body, has_alpha) = if let Some(body) = value
        .strip_prefix("rgba(")
        .and_then(|value| value.strip_suffix(')'))
    {
        (body, true)
    } else {
        let body = value
            .strip_prefix("rgb(")
            .and_then(|value| value.strip_suffix(')'))?;
        (body, false)
    };

    let components = body.split(',').map(str::trim).collect::<Vec<_>>();
    if components.len() != if has_alpha { 4 } else { 3 } {
        return None;
    }

    let channel = |value: &str| -> Option<u8> {
        let number = value.parse::<f64>().ok()?;
        if !number.is_finite() {
            return None;
        }
        Some(number.round().clamp(0.0, 255.0) as u8)
    };

    let alpha = if has_alpha {
        let number = components[3].parse::<f64>().ok()?;
        if !number.is_finite() {
            return None;
        }
        (number.clamp(0.0, 1.0) * 255.0).round() as u8
    } else {
        255
    };

    Some([
        channel(components[0])?,
        channel(components[1])?,
        channel(components[2])?,
        alpha,
    ])
}

fn blend_canvas_pixel(destination: &mut [u8], color: [u8; 4], global_alpha: f64) {
    let source_alpha = (color[3] as f64 / 255.0) * global_alpha.clamp(0.0, 1.0);
    if source_alpha <= 0.0 {
        return;
    }

    if source_alpha >= 1.0 {
        destination.copy_from_slice(&color);
        return;
    }

    let destination_alpha = destination[3] as f64 / 255.0;
    let output_alpha = source_alpha + destination_alpha * (1.0 - source_alpha);
    if output_alpha <= 0.0 {
        destination.fill(0);
        return;
    }

    for channel in 0..3 {
        let source = color[channel] as f64;
        let old = destination[channel] as f64;
        let output =
            (source * source_alpha + old * destination_alpha * (1.0 - source_alpha)) / output_alpha;
        destination[channel] = output.round().clamp(0.0, 255.0) as u8;
    }

    destination[3] = (output_alpha * 255.0).round().clamp(0.0, 255.0) as u8;
}

fn canvas_draw_rect(
    surface: &mut CanvasSurface,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    color: Option<[u8; 4]>,
    global_alpha: f64,
) {
    if ![x, y, width, height].iter().all(|value| value.is_finite())
        || width == 0.0
        || height == 0.0
        || surface.width == 0
        || surface.height == 0
    {
        return;
    }

    let left = x.min(x + width).floor().max(0.0);
    let top = y.min(y + height).floor().max(0.0);
    let right = x.max(x + width).ceil().min(surface.width as f64);
    let bottom = y.max(y + height).ceil().min(surface.height as f64);

    if right <= left || bottom <= top {
        return;
    }

    for row in top as u32..bottom as u32 {
        for column in left as u32..right as u32 {
            let offset = ((row as usize * surface.width as usize) + column as usize) * 4;
            let pixel = &mut surface.rgba[offset..offset + 4];
            if let Some(color) = color {
                blend_canvas_pixel(pixel, color, global_alpha);
            } else {
                pixel.fill(0);
            }
        }
    }
}

fn draw_canvas_stroke_rect(surface: &mut CanvasSurface, x: f64, y: f64, width: f64, height: f64) {
    if ![x, y, width, height].iter().all(|value| value.is_finite()) || width == 0.0 || height == 0.0
    {
        return;
    }

    let (x, width) = if width < 0.0 {
        (x + width, -width)
    } else {
        (x, width)
    };
    let (y, height) = if height < 0.0 {
        (y + height, -height)
    } else {
        (y, height)
    };

    let line_width = surface.line_width.max(0.0);
    if line_width == 0.0 {
        return;
    }

    let Some(color) = parse_canvas_color(&surface.stroke_style) else {
        return;
    };
    let alpha = surface.global_alpha;

    canvas_draw_rect(surface, x, y, width, line_width, Some(color), alpha);
    canvas_draw_rect(
        surface,
        x,
        y + height - line_width,
        width,
        line_width,
        Some(color),
        alpha,
    );
    canvas_draw_rect(
        surface,
        x,
        y + line_width,
        line_width,
        (height - 2.0 * line_width).max(0.0),
        Some(color),
        alpha,
    );
    canvas_draw_rect(
        surface,
        x + width - line_width,
        y + line_width,
        line_width,
        (height - 2.0 * line_width).max(0.0),
        Some(color),
        alpha,
    );
}

impl HostObject for Canvas2DContext {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn get(&self, property: &str) -> Result<JsValue, JsError> {
        match property {
            "canvas" => {
                let environment = self.environment.upgrade().ok_or_else(|| {
                    JsError::Type("Canvas environment is no longer available".into())
                })?;
                wrap_node(&environment, self.node_id)
            }
            "fillStyle" | "strokeStyle" | "globalAlpha" | "lineWidth" => {
                let surface = self
                    .surface
                    .try_borrow()
                    .map_err(|_| JsError::Type("Canvas surface is already borrowed".into()))?;
                match property {
                    "fillStyle" => Ok(JsValue::String(surface.fill_style.clone())),
                    "strokeStyle" => Ok(JsValue::String(surface.stroke_style.clone())),
                    "globalAlpha" => Ok(JsValue::Number(surface.global_alpha)),
                    _ => Ok(JsValue::Number(surface.line_width)),
                }
            }
            "fillRect" => {
                let surface = self.surface.clone();
                Ok(JsValue::native_function("fillRect", move |arguments| {
                    let x = canvas_argument_number(arguments, 0);
                    let y = canvas_argument_number(arguments, 1);
                    let width = canvas_argument_number(arguments, 2);
                    let height = canvas_argument_number(arguments, 3);
                    let mut surface = surface
                        .try_borrow_mut()
                        .map_err(|_| JsError::Type("Canvas surface is already borrowed".into()))?;
                    let color = parse_canvas_color(&surface.fill_style);
                    let alpha = surface.global_alpha;
                    if let Some(color) = color {
                        canvas_draw_rect(&mut surface, x, y, width, height, Some(color), alpha);
                    }
                    Ok(JsValue::Undefined)
                }))
            }
            "clearRect" => {
                let surface = self.surface.clone();
                Ok(JsValue::native_function("clearRect", move |arguments| {
                    let x = canvas_argument_number(arguments, 0);
                    let y = canvas_argument_number(arguments, 1);
                    let width = canvas_argument_number(arguments, 2);
                    let height = canvas_argument_number(arguments, 3);
                    let mut surface = surface
                        .try_borrow_mut()
                        .map_err(|_| JsError::Type("Canvas surface is already borrowed".into()))?;
                    canvas_draw_rect(&mut surface, x, y, width, height, None, 1.0);
                    Ok(JsValue::Undefined)
                }))
            }
            "strokeRect" => {
                let surface = self.surface.clone();
                Ok(JsValue::native_function("strokeRect", move |arguments| {
                    let x = canvas_argument_number(arguments, 0);
                    let y = canvas_argument_number(arguments, 1);
                    let width = canvas_argument_number(arguments, 2);
                    let height = canvas_argument_number(arguments, 3);
                    let mut surface = surface
                        .try_borrow_mut()
                        .map_err(|_| JsError::Type("Canvas surface is already borrowed".into()))?;
                    draw_canvas_stroke_rect(&mut surface, x, y, width, height);
                    Ok(JsValue::Undefined)
                }))
            }
            "save" => {
                let surface = self.surface.clone();
                Ok(JsValue::native_function("save", move |_| {
                    let mut surface = surface
                        .try_borrow_mut()
                        .map_err(|_| JsError::Type("Canvas surface is already borrowed".into()))?;
                    if surface.saved_states.len() < 256 {
                        let state = surface.drawing_state();
                        surface.saved_states.push(state);
                    }
                    Ok(JsValue::Undefined)
                }))
            }
            "restore" => {
                let surface = self.surface.clone();
                Ok(JsValue::native_function("restore", move |_| {
                    let mut surface = surface
                        .try_borrow_mut()
                        .map_err(|_| JsError::Type("Canvas surface is already borrowed".into()))?;
                    if let Some(state) = surface.saved_states.pop() {
                        surface.restore_drawing_state(state);
                    }
                    Ok(JsValue::Undefined)
                }))
            }
            _ => Ok(self
                .properties
                .try_borrow()
                .map_err(|_| {
                    JsError::Type("Canvas context properties are already borrowed".into())
                })?
                .get(property)
                .cloned()
                .unwrap_or(JsValue::Undefined)),
        }
    }

    fn set(&self, property: &str, value: JsValue) -> Result<(), JsError> {
        match property {
            "fillStyle" | "strokeStyle" | "globalAlpha" | "lineWidth" => {
                let mut surface = self
                    .surface
                    .try_borrow_mut()
                    .map_err(|_| JsError::Type("Canvas surface is already borrowed".into()))?;
                match property {
                    "fillStyle" => surface.fill_style = value.to_js_string(),
                    "strokeStyle" => surface.stroke_style = value.to_js_string(),
                    "globalAlpha" => {
                        let number = match value {
                            JsValue::Number(value) => value,
                            JsValue::String(ref value) => {
                                value.trim().parse::<f64>().unwrap_or(f64::NAN)
                            }
                            _ => f64::NAN,
                        };
                        if number.is_finite() && (0.0..=1.0).contains(&number) {
                            surface.global_alpha = number;
                        }
                    }
                    "lineWidth" => {
                        let number = match value {
                            JsValue::Number(value) => value,
                            JsValue::String(ref value) => {
                                value.trim().parse::<f64>().unwrap_or(f64::NAN)
                            }
                            _ => f64::NAN,
                        };
                        if number.is_finite() && number > 0.0 {
                            surface.line_width = number;
                        }
                    }
                    _ => {}
                }
                Ok(())
            }
            "canvas" => Err(JsError::Type("Canvas context canvas is read-only".into())),
            _ => {
                let mut properties = self.properties.try_borrow_mut().map_err(|_| {
                    JsError::Type("Canvas context properties are already borrowed".into())
                })?;
                if !properties.contains_key(property) && properties.len() >= 10_000 {
                    return Err(JsError::LimitExceeded("canvas context properties"));
                }
                properties.insert(property.to_owned(), value);
                Ok(())
            }
        }
    }

    fn has_property(&self, property: &str) -> Result<bool, JsError> {
        Ok(!matches!(self.get(property)?, JsValue::Undefined))
    }
}

const MAX_WINDOW_PROPERTIES: usize = 10_000;

#[derive(Debug)]
struct LocationHost {
    url: Url,
}

impl LocationHost {
    fn new(document_url: Option<&str>) -> Self {
        let url = document_url
            .and_then(|value| Url::parse(value).ok())
            .unwrap_or_else(|| Url::parse("about:blank").expect("valid about:blank URL"));

        Self { url }
    }
}

impl HostObject for LocationHost {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn get(&self, property: &str) -> Result<JsValue, JsError> {
        let value = match property {
            "href" => self.url.as_str().to_owned(),
            "origin" => self.url.origin().ascii_serialization(),
            "protocol" => format!("{}:", self.url.scheme()),
            "host" => {
                let hostname = self.url.host_str().unwrap_or("");
                let hostname = if hostname.contains(':') && !hostname.starts_with('[') {
                    format!("[{hostname}]")
                } else {
                    hostname.to_owned()
                };
                match self.url.port() {
                    Some(port) => format!("{hostname}:{port}"),
                    None => hostname,
                }
            }
            "hostname" => self.url.host_str().unwrap_or("").to_owned(),
            "port" => self
                .url
                .port()
                .map_or_else(String::new, |port| port.to_string()),
            "pathname" => self.url.path().to_owned(),
            "search" => self
                .url
                .query()
                .map_or_else(String::new, |query| format!("?{query}")),
            "hash" => self
                .url
                .fragment()
                .map_or_else(String::new, |fragment| format!("#{fragment}")),
            "username" => self.url.username().to_owned(),
            "password" => self.url.password().unwrap_or("").to_owned(),
            "toString" | "toLocaleString" => {
                let href = self.url.as_str().to_owned();
                return Ok(JsValue::native_function(property, move |_| {
                    Ok(JsValue::String(href.clone()))
                }));
            }
            _ => return Ok(JsValue::Undefined),
        };

        Ok(JsValue::String(value))
    }

    fn set(&self, property: &str, _value: JsValue) -> Result<(), JsError> {
        Err(JsError::Type(format!(
            "Location property '{property}' is read-only"
        )))
    }

    fn has_property(&self, property: &str) -> Result<bool, JsError> {
        Ok(matches!(
            property,
            "href"
                | "origin"
                | "protocol"
                | "host"
                | "hostname"
                | "port"
                | "pathname"
                | "search"
                | "hash"
                | "username"
                | "password"
                | "toString"
                | "toLocaleString"
        ))
    }

    fn delete(&self, _property: &str) -> Result<bool, JsError> {
        Ok(false)
    }
}

#[derive(Debug)]
struct WindowHost {
    self_reference: Weak<WindowHost>,
    document: Rc<dyn HostObject>,
    navigator: Rc<dyn HostObject>,
    location: Rc<dyn HostObject>,
    environment: Rc<DomEnvironment>,
    events: Weak<EventRegistry>,
    target: NodeId,
    properties: RefCell<HashMap<String, JsValue>>,
    accessors: RefCell<HashMap<String, HostAccessorDescriptor>>,
    non_enumerable: RefCell<HashSet<String>>,
}

impl HostObject for WindowHost {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn prototype(&self) -> Option<JsValue> {
        self.environment
            .interface_prototypes
            .try_borrow()
            .ok()?
            .window
            .clone()
    }

    fn get(&self, property: &str) -> Result<JsValue, JsError> {
        match property {
            "window" | "self" | "globalThis" => self
                .self_reference
                .upgrade()
                .map(|window| {
                    let window: Rc<dyn HostObject> = window;
                    JsValue::HostObject(window)
                })
                .ok_or_else(|| JsError::Type("Window object is no longer available".into())),
            "document" => Ok(JsValue::HostObject(self.document.clone())),
            "navigator" => Ok(JsValue::HostObject(self.navigator.clone())),
            "location" => Ok(JsValue::HostObject(self.location.clone())),
            "addEventListener" => {
                let events = self.events.clone();
                let target = self.target;
                Ok(JsValue::native_function(
                    "addEventListener",
                    move |arguments| window_add_event_listener(&events, target, arguments),
                ))
            }
            "removeEventListener" => {
                let events = self.events.clone();
                let target = self.target;
                Ok(JsValue::native_function(
                    "removeEventListener",
                    move |arguments| window_remove_event_listener(&events, target, arguments),
                ))
            }
            "dispatchEvent" => {
                let environment = self.environment.clone();
                let events = self.events.clone();
                let target = self.target;
                Ok(JsValue::native_function_with_context(
                    "dispatchEvent",
                    move |arguments, context| {
                        window_dispatch_event(&environment, &events, target, arguments, context)
                    },
                ))
            }
            _ => Ok(self
                .properties
                .try_borrow()
                .map_err(|_| JsError::Type("Window properties are already borrowed".into()))?
                .get(property)
                .cloned()
                .unwrap_or(JsValue::Undefined)),
        }
    }

    fn has_property(&self, property: &str) -> Result<bool, JsError> {
        match property {
            "window"
            | "self"
            | "globalThis"
            | "document"
            | "navigator"
            | "location"
            | "addEventListener"
            | "removeEventListener"
            | "dispatchEvent" => Ok(true),
            _ => {
                let has_data = self
                    .properties
                    .try_borrow()
                    .map_err(|_| JsError::Type("Window properties are already borrowed".into()))?
                    .contains_key(property);
                let has_accessor = self
                    .accessors
                    .try_borrow()
                    .map_err(|_| JsError::Type("Window accessors are already borrowed".into()))?
                    .contains_key(property);
                Ok(has_data || has_accessor)
            }
        }
    }

    fn delete(&self, property: &str) -> Result<bool, JsError> {
        match property {
            "window"
            | "self"
            | "globalThis"
            | "document"
            | "navigator"
            | "location"
            | "addEventListener"
            | "removeEventListener"
            | "dispatchEvent" => Ok(false),
            _ => {
                let accessor = self
                    .accessors
                    .try_borrow()
                    .map_err(|_| JsError::Type("Window accessors are already borrowed".into()))?
                    .get(property)
                    .cloned();
                if let Some(accessor) = accessor {
                    if !accessor.configurable {
                        return Ok(false);
                    }
                    self.accessors
                        .try_borrow_mut()
                        .map_err(|_| JsError::Type("Window accessors are already borrowed".into()))?
                        .remove(property);
                    return Ok(true);
                }
                self.properties
                    .try_borrow_mut()
                    .map_err(|_| JsError::Type("Window properties are already borrowed".into()))?
                    .remove(property);
                self.non_enumerable
                    .try_borrow_mut()
                    .map_err(|_| JsError::Type("Window metadata is already borrowed".into()))?
                    .remove(property);
                Ok(true)
            }
        }
    }

    fn accessor_descriptor(
        &self,
        property: &str,
    ) -> Result<Option<HostAccessorDescriptor>, JsError> {
        Ok(self
            .accessors
            .try_borrow()
            .map_err(|_| JsError::Type("Window accessors are already borrowed".into()))?
            .get(property)
            .cloned())
    }

    fn define_accessor(
        &self,
        property: &str,
        descriptor: HostAccessorDescriptor,
    ) -> Result<bool, JsError> {
        if matches!(
            property,
            "window"
                | "self"
                | "globalThis"
                | "document"
                | "navigator"
                | "location"
                | "addEventListener"
                | "removeEventListener"
                | "dispatchEvent"
        ) {
            return Ok(false);
        }

        let exists = self.has_property(property)?;
        if !exists {
            let count = self.properties.borrow().len() + self.accessors.borrow().len();
            if count >= MAX_WINDOW_PROPERTIES {
                return Err(JsError::LimitExceeded("window properties"));
            }
        }

        self.properties
            .try_borrow_mut()
            .map_err(|_| JsError::Type("Window properties are already borrowed".into()))?
            .remove(property);
        self.non_enumerable
            .try_borrow_mut()
            .map_err(|_| JsError::Type("Window metadata is already borrowed".into()))?
            .remove(property);
        self.accessors
            .try_borrow_mut()
            .map_err(|_| JsError::Type("Window accessors are already borrowed".into()))?
            .insert(property.to_owned(), descriptor);
        Ok(true)
    }

    fn define_data_property(
        &self,
        property: &str,
        value: JsValue,
        enumerable: bool,
    ) -> Result<bool, JsError> {
        if matches!(
            property,
            "window"
                | "self"
                | "globalThis"
                | "document"
                | "navigator"
                | "location"
                | "addEventListener"
                | "removeEventListener"
                | "dispatchEvent"
        ) {
            return Ok(false);
        }

        if self
            .accessors
            .try_borrow()
            .map_err(|_| JsError::Type("Window accessors are already borrowed".into()))?
            .contains_key(property)
        {
            return Ok(false);
        }

        let exists = self
            .properties
            .try_borrow()
            .map_err(|_| JsError::Type("Window properties are already borrowed".into()))?
            .contains_key(property);

        if !exists {
            let count = self
                .properties
                .try_borrow()
                .map_err(|_| JsError::Type("Window properties are already borrowed".into()))?
                .len()
                + self
                    .accessors
                    .try_borrow()
                    .map_err(|_| JsError::Type("Window accessors are already borrowed".into()))?
                    .len();

            if count >= MAX_WINDOW_PROPERTIES {
                return Err(JsError::LimitExceeded("window properties"));
            }
        }

        self.properties
            .try_borrow_mut()
            .map_err(|_| JsError::Type("Window properties are already borrowed".into()))?
            .insert(property.to_owned(), value);

        let mut metadata = self
            .non_enumerable
            .try_borrow_mut()
            .map_err(|_| JsError::Type("Window metadata is already borrowed".into()))?;

        if enumerable {
            metadata.remove(property);
        } else {
            metadata.insert(property.to_owned());
        }

        Ok(true)
    }

    fn own_property_keys(
        &self,
        include_non_enumerable: bool,
    ) -> Result<Option<Vec<String>>, JsError> {
        let non_enumerable = self
            .non_enumerable
            .try_borrow()
            .map_err(|_| JsError::Type("Window metadata is already borrowed".into()))?;

        let mut keys = self
            .properties
            .try_borrow()
            .map_err(|_| JsError::Type("Window properties are already borrowed".into()))?
            .keys()
            .filter(|property| include_non_enumerable || !non_enumerable.contains(*property))
            .cloned()
            .collect::<Vec<_>>();
        keys.extend(
            self.accessors
                .try_borrow()
                .map_err(|_| JsError::Type("Window accessors are already borrowed".into()))?
                .iter()
                .filter(|(_, descriptor)| include_non_enumerable || descriptor.enumerable)
                .map(|(property, _)| property.clone()),
        );
        if include_non_enumerable {
            keys.extend([
                "location".to_owned(),
                "addEventListener".to_owned(),
                "removeEventListener".to_owned(),
                "dispatchEvent".to_owned(),
            ]);
        }
        keys.sort();
        keys.dedup();
        Ok(Some(keys))
    }

    fn set(&self, property: &str, value: JsValue) -> Result<(), JsError> {
        match property {
            "window"
            | "self"
            | "globalThis"
            | "document"
            | "navigator"
            | "location"
            | "addEventListener"
            | "removeEventListener"
            | "dispatchEvent" => Err(JsError::Type(format!(
                "Window property '{property}' is read-only"
            ))),
            _ => {
                let mut properties = self
                    .properties
                    .try_borrow_mut()
                    .map_err(|_| JsError::Type("Window properties are already borrowed".into()))?;

                if !properties.contains_key(property) && properties.len() >= MAX_WINDOW_PROPERTIES {
                    return Err(JsError::LimitExceeded("window properties"));
                }

                properties.insert(property.to_owned(), value);
                Ok(())
            }
        }
    }
}

fn window_add_event_listener(
    events: &Weak<EventRegistry>,
    target: NodeId,
    arguments: &[JsValue],
) -> Result<JsValue, JsError> {
    let event_type = argument_string(arguments, 0, "addEventListener")?;
    let callback = required_argument(arguments, 1, "addEventListener")?.clone();

    if !matches!(&callback, JsValue::Function(_) | JsValue::NativeFunction(_)) {
        return Err(JsError::Type(
            "addEventListener requires a callable listener".into(),
        ));
    }

    if event_type.is_empty() {
        return Ok(JsValue::Undefined);
    }

    let (capture, once) = listener_options(arguments.get(2));
    let events = events
        .upgrade()
        .ok_or_else(|| JsError::Type("DOM event registry is unavailable".into()))?;
    let mut registry = events
        .listeners
        .try_borrow_mut()
        .map_err(|_| JsError::Type("DOM event registry is already borrowed".into()))?;

    let listeners = registry.entry(target).or_default();
    if listeners.iter().any(|listener| {
        listener.event_type == event_type
            && listener.capture == capture
            && listener.callback == callback
    }) {
        return Ok(JsValue::Undefined);
    }

    if listeners.len() >= 10_000 {
        return Err(JsError::LimitExceeded("event listeners per target"));
    }

    let id = events.next_listener_id.get();
    let next_id = id
        .checked_add(1)
        .ok_or(JsError::LimitExceeded("event listener identifiers"))?;
    events.next_listener_id.set(next_id);
    listeners.push(DomEventListener {
        id,
        event_type,
        callback,
        capture,
        once,
    });

    Ok(JsValue::Undefined)
}

fn window_remove_event_listener(
    events: &Weak<EventRegistry>,
    target: NodeId,
    arguments: &[JsValue],
) -> Result<JsValue, JsError> {
    let event_type = argument_string(arguments, 0, "removeEventListener")?;
    let callback = required_argument(arguments, 1, "removeEventListener")?.clone();
    let (capture, _) = listener_options(arguments.get(2));

    let Some(events) = events.upgrade() else {
        return Ok(JsValue::Undefined);
    };
    let mut registry = events
        .listeners
        .try_borrow_mut()
        .map_err(|_| JsError::Type("DOM event registry is already borrowed".into()))?;

    let remove_entry = if let Some(listeners) = registry.get_mut(&target) {
        listeners.retain(|listener| {
            !(listener.event_type == event_type
                && listener.capture == capture
                && listener.callback == callback)
        });
        listeners.is_empty()
    } else {
        false
    };

    if remove_entry {
        registry.remove(&target);
    }

    Ok(JsValue::Undefined)
}

fn window_dispatch_event(
    environment: &Rc<DomEnvironment>,
    events: &Weak<EventRegistry>,
    target: NodeId,
    arguments: &[JsValue],
    context: &mut CallContext<'_>,
) -> Result<JsValue, JsError> {
    let event_value = required_argument(arguments, 0, "dispatchEvent")?.clone();
    let JsValue::HostObject(host) = &event_value else {
        return Err(JsError::Type(
            "dispatchEvent requires an Event object".into(),
        ));
    };

    let event = host
        .as_any()
        .downcast_ref::<DomEvent>()
        .filter(|event| Rc::ptr_eq(&event.environment, environment))
        .ok_or_else(|| JsError::Type("Event belongs to a different DOM document".into()))?;

    let events = events
        .upgrade()
        .ok_or_else(|| JsError::Type("DOM event registry is unavailable".into()))?;

    dispatch_dom_event(
        environment,
        &events,
        target,
        event.state.clone(),
        &event_value,
        context,
    )
}

#[derive(Debug)]
struct NavigatorHost;

impl HostObject for NavigatorHost {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn get(&self, property: &str) -> Result<JsValue, JsError> {
        match property {
            "language" => Ok(JsValue::String("en-US".into())),
            "languages" => JsValue::array(vec![
                JsValue::String("en-US".into()),
                JsValue::String("en".into()),
            ]),
            "onLine" => Ok(JsValue::Boolean(true)),
            "userAgent" => Ok(JsValue::String(
                "Mozilla/5.0 (X11; Linux x86_64) KatzBrowser/0.1".into(),
            )),
            _ => Ok(JsValue::Undefined),
        }
    }

    fn set(&self, property: &str, _value: JsValue) -> Result<(), JsError> {
        Err(JsError::Type(format!(
            "Navigator property '{property}' is read-only or unavailable"
        )))
    }
}

impl DomEvent {
    fn keyboard_property(&self, property: &str) -> Result<JsValue, JsError> {
        let state = self
            .state
            .try_borrow()
            .map_err(|_| JsError::Type("Event is already borrowed".into()))?;

        let Some(keyboard) = state.keyboard.as_ref() else {
            return Ok(JsValue::Undefined);
        };

        Ok(match property {
            "key" => JsValue::String(keyboard.key.clone()),
            "code" => JsValue::String(keyboard.code.clone()),
            "repeat" => JsValue::Boolean(keyboard.repeat),
            _ => JsValue::Undefined,
        })
    }

    fn mouse_property(&self, property: &str) -> Result<JsValue, JsError> {
        let state = self
            .state
            .try_borrow()
            .map_err(|_| JsError::Type("Event is already borrowed".into()))?;

        let Some(mouse) = state.mouse.as_ref() else {
            return Ok(JsValue::Undefined);
        };

        Ok(match property {
            "clientX" => JsValue::Number(mouse.client_x),
            "clientY" => JsValue::Number(mouse.client_y),
            "button" => JsValue::Number(mouse.button as f64),
            "buttons" => JsValue::Number(mouse.buttons as f64),
            _ => JsValue::Undefined,
        })
    }

    fn modifier_property(&self, property: &str) -> Result<JsValue, JsError> {
        let state = self
            .state
            .try_borrow()
            .map_err(|_| JsError::Type("Event is already borrowed".into()))?;

        let value = if let Some(keyboard) = state.keyboard.as_ref() {
            match property {
                "shiftKey" => keyboard.shift_key,
                "ctrlKey" => keyboard.ctrl_key,
                "altKey" => keyboard.alt_key,
                "metaKey" => keyboard.meta_key,
                _ => return Ok(JsValue::Undefined),
            }
        } else if let Some(mouse) = state.mouse.as_ref() {
            match property {
                "shiftKey" => mouse.shift_key,
                "ctrlKey" => mouse.ctrl_key,
                "altKey" => mouse.alt_key,
                "metaKey" => mouse.meta_key,
                _ => return Ok(JsValue::Undefined),
            }
        } else {
            return Ok(JsValue::Undefined);
        };

        Ok(JsValue::Boolean(value))
    }
}

fn dom_event_has_builtin_property(property: &str) -> bool {
    matches!(
        property,
        "type"
            | "bubbles"
            | "cancelable"
            | "detail"
            | "defaultPrevented"
            | "eventPhase"
            | "target"
            | "currentTarget"
            | "key"
            | "code"
            | "repeat"
            | "clientX"
            | "clientY"
            | "button"
            | "buttons"
            | "shiftKey"
            | "ctrlKey"
            | "altKey"
            | "metaKey"
            | "preventDefault"
            | "stopPropagation"
            | "stopImmediatePropagation"
            | "initMouseEvent"
            | "initCustomEvent"
            | "initEvent"
    )
}

impl HostObject for DomEvent {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn prototype(&self) -> Option<JsValue> {
        if let Some(prototype) = self.prototype_override.try_borrow().ok()?.as_ref() {
            return prototype.clone();
        }

        let is_mouse_event = self.state.try_borrow().ok()?.mouse.is_some();
        let prototypes = self.environment.interface_prototypes.try_borrow().ok()?;

        if is_mouse_event {
            prototypes
                .mouse_event
                .clone()
                .or_else(|| prototypes.event.clone())
        } else {
            prototypes.event.clone()
        }
    }

    fn set_prototype(&self, prototype: Option<JsValue>) -> Result<bool, JsError> {
        *self
            .prototype_override
            .try_borrow_mut()
            .map_err(|_| JsError::Type("Event prototype is already borrowed".into()))? =
            Some(prototype);
        Ok(true)
    }

    fn get(&self, property: &str) -> Result<JsValue, JsError> {
        match property {
            "type" => Ok(JsValue::String(
                self.state
                    .try_borrow()
                    .map_err(|_| JsError::Type("Event is already borrowed".into()))?
                    .event_type
                    .clone(),
            )),
            "bubbles" => Ok(JsValue::Boolean(
                self.state
                    .try_borrow()
                    .map_err(|_| JsError::Type("Event is already borrowed".into()))?
                    .bubbles,
            )),
            "cancelable" => Ok(JsValue::Boolean(
                self.state
                    .try_borrow()
                    .map_err(|_| JsError::Type("Event is already borrowed".into()))?
                    .cancelable,
            )),
            "detail" => {
                let detail = self
                    .state
                    .try_borrow()
                    .map_err(|_| JsError::Type("Event is already borrowed".into()))?
                    .detail
                    .clone();
                Ok(detail.unwrap_or(JsValue::Undefined))
            }
            "defaultPrevented" => Ok(JsValue::Boolean(
                self.state
                    .try_borrow()
                    .map_err(|_| JsError::Type("Event is already borrowed".into()))?
                    .default_prevented,
            )),
            "eventPhase" => Ok(JsValue::Number(
                self.state
                    .try_borrow()
                    .map_err(|_| JsError::Type("Event is already borrowed".into()))?
                    .event_phase as f64,
            )),
            "target" | "currentTarget" => {
                let id = {
                    let state = self
                        .state
                        .try_borrow()
                        .map_err(|_| JsError::Type("Event is already borrowed".into()))?;
                    if property == "target" {
                        state.target
                    } else {
                        state.current_target
                    }
                };

                match id {
                    Some(id) => wrap_node(&self.environment, id),
                    None => Ok(JsValue::Null),
                }
            }
            "key" | "code" | "repeat" => self.keyboard_property(property),
            "clientX" | "clientY" | "button" | "buttons" => self.mouse_property(property),
            "shiftKey" | "ctrlKey" | "altKey" | "metaKey" => self.modifier_property(property),
            "preventDefault" => {
                let state = self.state.clone();
                Ok(JsValue::native_function(
                    "preventDefault",
                    move |_arguments| {
                        let mut state = state
                            .try_borrow_mut()
                            .map_err(|_| JsError::Type("Event is already borrowed".into()))?;
                        if state.cancelable && state.dispatching {
                            state.default_prevented = true;
                        }
                        Ok(JsValue::Undefined)
                    },
                ))
            }
            "stopPropagation" => {
                let state = self.state.clone();
                Ok(JsValue::native_function(
                    "stopPropagation",
                    move |_arguments| {
                        let mut state = state
                            .try_borrow_mut()
                            .map_err(|_| JsError::Type("Event is already borrowed".into()))?;
                        if state.dispatching {
                            state.stop_propagation = true;
                        }
                        Ok(JsValue::Undefined)
                    },
                ))
            }
            "stopImmediatePropagation" => {
                let state = self.state.clone();
                Ok(JsValue::native_function(
                    "stopImmediatePropagation",
                    move |_arguments| {
                        let mut state = state
                            .try_borrow_mut()
                            .map_err(|_| JsError::Type("Event is already borrowed".into()))?;
                        if state.dispatching {
                            state.stop_propagation = true;
                            state.stop_immediate = true;
                        }
                        Ok(JsValue::Undefined)
                    },
                ))
            }
            "initMouseEvent" => {
                let is_mouse_event = self
                    .state
                    .try_borrow()
                    .map_err(|_| JsError::Type("Event is already borrowed".into()))?
                    .mouse
                    .is_some();

                if !is_mouse_event {
                    return Ok(JsValue::Undefined);
                }

                let state = self.state.clone();
                Ok(JsValue::native_function(
                    "initMouseEvent",
                    move |arguments| {
                        let event_type = argument_string(arguments, 0, "initMouseEvent")?;
                        let number = |index: usize| {
                            arguments.get(index).map(JsValue::to_number).unwrap_or(0.0)
                        };
                        let flag =
                            |index: usize| arguments.get(index).is_some_and(JsValue::is_truthy);

                        let mouse = MouseEventData {
                            client_x: number(7),
                            client_y: number(8),
                            button: number(13) as i16,
                            buttons: 0,
                            ctrl_key: flag(9),
                            alt_key: flag(10),
                            shift_key: flag(11),
                            meta_key: flag(12),
                        };

                        let mut state = state
                            .try_borrow_mut()
                            .map_err(|_| JsError::Type("Event is already borrowed".into()))?;

                        if state.dispatching {
                            return Err(JsError::Type(
                                "Cannot initialize an event while dispatching".into(),
                            ));
                        }

                        state.event_type = event_type;
                        state.bubbles = flag(1);
                        state.cancelable = flag(2);
                        state.default_prevented = false;
                        state.mouse = Some(mouse);
                        state.initialized = true;
                        state.target = None;
                        state.current_target = None;
                        state.event_phase = 0;
                        state.stop_propagation = false;
                        state.stop_immediate = false;

                        Ok(JsValue::Undefined)
                    },
                ))
            }
            "initCustomEvent" => {
                let is_custom_event = self
                    .state
                    .try_borrow()
                    .map_err(|_| JsError::Type("Event is already borrowed".into()))?
                    .detail
                    .is_some();

                if !is_custom_event {
                    return Ok(JsValue::Undefined);
                }

                let state = self.state.clone();
                Ok(JsValue::native_function(
                    "initCustomEvent",
                    move |arguments| {
                        let event_type = argument_string(arguments, 0, "initCustomEvent")?;
                        let bubbles = arguments.get(1).is_some_and(JsValue::is_truthy);
                        let cancelable = arguments.get(2).is_some_and(JsValue::is_truthy);
                        let detail = arguments.get(3).cloned().unwrap_or(JsValue::Null);

                        let mut state = state
                            .try_borrow_mut()
                            .map_err(|_| JsError::Type("Event is already borrowed".into()))?;

                        if state.dispatching {
                            return Err(JsError::Type(
                                "Cannot initialize an event while dispatching".into(),
                            ));
                        }

                        state.event_type = event_type;
                        state.bubbles = bubbles;
                        state.cancelable = cancelable;
                        state.default_prevented = false;
                        state.detail = Some(detail);
                        state.initialized = true;
                        state.target = None;
                        state.current_target = None;
                        state.event_phase = 0;
                        state.stop_propagation = false;
                        state.stop_immediate = false;

                        Ok(JsValue::Undefined)
                    },
                ))
            }
            "initEvent" => {
                let state = self.state.clone();
                Ok(JsValue::native_function("initEvent", move |arguments| {
                    let event_type = argument_string(arguments, 0, "initEvent")?;
                    let bubbles = arguments.get(1).is_some_and(JsValue::is_truthy);
                    let cancelable = arguments.get(2).is_some_and(JsValue::is_truthy);
                    let mut state = state
                        .try_borrow_mut()
                        .map_err(|_| JsError::Type("Event is already borrowed".into()))?;

                    if state.dispatching {
                        return Err(JsError::Type(
                            "Cannot initialize an event while dispatching".into(),
                        ));
                    }

                    state.event_type = event_type;
                    state.bubbles = bubbles;
                    state.cancelable = cancelable;
                    state.default_prevented = false;
                    state.initialized = true;
                    state.target = None;
                    state.current_target = None;
                    state.event_phase = 0;
                    state.stop_propagation = false;
                    state.stop_immediate = false;
                    Ok(JsValue::Undefined)
                }))
            }
            _ => Ok(self
                .properties
                .try_borrow()
                .map_err(|_| JsError::Type("Event properties are already borrowed".into()))?
                .get(property)
                .cloned()
                .unwrap_or(JsValue::Undefined)),
        }
    }

    fn set(&self, property: &str, value: JsValue) -> Result<(), JsError> {
        if dom_event_has_builtin_property(property) {
            return Err(JsError::Type(format!(
                "Event property '{property}' is read-only or unavailable"
            )));
        }

        let mut properties = self
            .properties
            .try_borrow_mut()
            .map_err(|_| JsError::Type("Event properties are already borrowed".into()))?;

        if !properties.contains_key(property) && properties.len() >= MAX_DOM_NODE_PROPERTIES {
            return Err(JsError::LimitExceeded("DOM event properties"));
        }

        properties.insert(property.to_owned(), value);
        Ok(())
    }

    fn delete(&self, property: &str) -> Result<bool, JsError> {
        if dom_event_has_builtin_property(property) {
            return Ok(false);
        }

        let removed = self
            .properties
            .try_borrow_mut()
            .map_err(|_| JsError::Type("Event properties are already borrowed".into()))?
            .remove(property)
            .is_some();

        self.non_enumerable
            .try_borrow_mut()
            .map_err(|_| JsError::Type("Event descriptors are already borrowed".into()))?
            .remove(property);

        Ok(removed)
    }

    fn has_property(&self, property: &str) -> Result<bool, JsError> {
        if dom_event_has_builtin_property(property) {
            return Ok(true);
        }

        if self
            .properties
            .try_borrow()
            .map_err(|_| JsError::Type("Event properties are already borrowed".into()))?
            .contains_key(property)
        {
            return Ok(true);
        }

        Ok(!matches!(self.get(property)?, JsValue::Undefined))
    }

    fn define_data_property(
        &self,
        property: &str,
        value: JsValue,
        enumerable: bool,
    ) -> Result<bool, JsError> {
        if dom_event_has_builtin_property(property) {
            return Ok(false);
        }

        {
            let mut properties = self
                .properties
                .try_borrow_mut()
                .map_err(|_| JsError::Type("Event properties are already borrowed".into()))?;

            if !properties.contains_key(property) && properties.len() >= MAX_DOM_NODE_PROPERTIES {
                return Err(JsError::LimitExceeded("DOM event properties"));
            }

            properties.insert(property.to_owned(), value);
        }

        let mut non_enumerable = self
            .non_enumerable
            .try_borrow_mut()
            .map_err(|_| JsError::Type("Event descriptors are already borrowed".into()))?;

        if enumerable {
            non_enumerable.remove(property);
        } else {
            non_enumerable.insert(property.to_owned());
        }

        Ok(true)
    }

    fn own_property_keys(
        &self,
        include_non_enumerable: bool,
    ) -> Result<Option<Vec<String>>, JsError> {
        let non_enumerable = self
            .non_enumerable
            .try_borrow()
            .map_err(|_| JsError::Type("Event descriptors are already borrowed".into()))?;
        let properties = self
            .properties
            .try_borrow()
            .map_err(|_| JsError::Type("Event properties are already borrowed".into()))?;

        Ok(Some(
            properties
                .keys()
                .filter(|property| include_non_enumerable || !non_enumerable.contains(*property))
                .cloned()
                .collect(),
        ))
    }
}

fn listener_options(options: Option<&JsValue>) -> (bool, bool) {
    match options {
        Some(JsValue::Boolean(capture)) => (*capture, false),
        Some(value) => (
            value
                .get_own_property("capture")
                .is_some_and(|value| value.is_truthy()),
            value
                .get_own_property("once")
                .is_some_and(|value| value.is_truthy()),
        ),
        None => (false, false),
    }
}

fn dispatch_simple_dom_event(
    environment: &Rc<DomEnvironment>,
    events: &Rc<EventRegistry>,
    target: NodeId,
    event_type: &str,
    context: &mut CallContext<'_>,
) -> Result<(), JsError> {
    let state = Rc::new(RefCell::new(DomEventState {
        event_type: event_type.to_owned(),
        bubbles: false,
        cancelable: false,
        default_prevented: false,
        keyboard: None,
        mouse: None,
        detail: None,
        initialized: true,
        dispatching: false,
        target: None,
        current_target: None,
        event_phase: 0,
        stop_propagation: false,
        stop_immediate: false,
    }));

    let event_value = JsValue::HostObject(Rc::new(DomEvent {
        environment: environment.clone(),
        state: state.clone(),
        prototype_override: RefCell::new(None),
        properties: RefCell::new(HashMap::new()),
        non_enumerable: RefCell::new(HashSet::new()),
    }));

    dispatch_dom_event(environment, events, target, state, &event_value, context)?;

    Ok(())
}

fn focus_dom_element(
    environment: &Rc<DomEnvironment>,
    events: &Rc<EventRegistry>,
    target: NodeId,
    context: &mut CallContext<'_>,
) -> Result<(), JsError> {
    let previous = {
        let mut document = borrow_document_mut(environment)?;

        let Some(node) = document.get(target) else {
            return Ok(());
        };

        if !matches!(node.kind(), NodeKind::Element(_)) || !document.is_connected(target) {
            return Ok(());
        }

        let previous = document.active_element();
        if previous == Some(target) {
            return Ok(());
        }

        // Clear old focus before running script from its blur listener.
        // That listener may synchronously focus another element.
        if previous.is_some() {
            document.clear_active_element();
        }
        previous
    };

    if let Some(previous) = previous {
        dispatch_simple_dom_event(environment, events, previous, "blur", context)?;
    }

    // Respect focus changes made by re-entrant blur listeners. The target
    // may also have been detached while the blur event was being dispatched.
    let should_dispatch_focus = {
        let mut document = borrow_document_mut(environment)?;

        let target_is_connected_element = document
            .get(target)
            .is_some_and(|node| matches!(node.kind(), NodeKind::Element(_)))
            && document.is_connected(target);

        if document.active_element().is_some() || !target_is_connected_element {
            false
        } else {
            document.set_active_element(target).map_err(dom_error)?;
            true
        }
    };

    if should_dispatch_focus {
        dispatch_simple_dom_event(environment, events, target, "focus", context)?;
    }

    Ok(())
}

fn blur_dom_element(
    environment: &Rc<DomEnvironment>,
    events: &Rc<EventRegistry>,
    target: NodeId,
    context: &mut CallContext<'_>,
) -> Result<(), JsError> {
    let was_active = {
        let mut document = borrow_document_mut(environment)?;

        if document.active_element() == Some(target) {
            document.clear_active_element();
            true
        } else {
            false
        }
    };

    if was_active {
        dispatch_simple_dom_event(environment, events, target, "blur", context)?;
    }

    Ok(())
}

fn event_handler_type(property: &str) -> Option<&str> {
    let event_type = property.strip_prefix("on")?;

    if event_type.is_empty()
        || !event_type
            .bytes()
            .all(|character| character.is_ascii_alphanumeric())
    {
        return None;
    }

    Some(event_type)
}

fn dispatch_dom_event(
    environment: &Rc<DomEnvironment>,
    events: &Rc<EventRegistry>,
    target: NodeId,
    state: Rc<RefCell<DomEventState>>,
    event_value: &JsValue,
    context: &mut CallContext<'_>,
) -> Result<JsValue, JsError> {
    let path = {
        let document = borrow_document(environment)?;
        let mut path = vec![target];
        let mut current = document
            .get(target)
            .ok_or_else(|| JsError::Type("Invalid event target".into()))?
            .parent();

        while let Some(id) = current {
            path.push(id);
            current = document
                .get(id)
                .ok_or_else(|| JsError::Type("Invalid event path node".into()))?
                .parent();
        }
        path
    };

    let (event_type, bubbles) = {
        let state = state
            .try_borrow()
            .map_err(|_| JsError::Type("Event is already borrowed".into()))?;
        if !state.initialized || state.event_type.is_empty() {
            return Err(JsError::Type(
                "Cannot dispatch an uninitialized Event".into(),
            ));
        }
        if state.dispatching {
            return Err(JsError::Type("Event is already being dispatched".into()));
        }
        (state.event_type.clone(), state.bubbles)
    };

    {
        let mut state = state
            .try_borrow_mut()
            .map_err(|_| JsError::Type("Event is already borrowed".into()))?;
        state.dispatching = true;
        state.target = Some(target);
        state.current_target = None;
        state.event_phase = 0;
        state.stop_propagation = false;
        state.stop_immediate = false;
    }

    let result = (|| {
        let mut reached_target = true;

        // Capture travels from the outermost ancestor down to the target's parent.
        for current in path.iter().skip(1).rev().copied() {
            set_event_position(&state, current, 1)?;
            invoke_event_listeners(
                events,
                current,
                &event_type,
                true,
                &state,
                event_value,
                context,
            )?;

            if state
                .try_borrow()
                .map_err(|_| JsError::Type("Event is already borrowed".into()))?
                .stop_propagation
            {
                reached_target = false;
                break;
            }
        }

        if reached_target {
            // At-target capture listeners run before at-target non-capture listeners.
            set_event_position(&state, target, 2)?;
            invoke_event_listeners(
                events,
                target,
                &event_type,
                true,
                &state,
                event_value,
                context,
            )?;

            let stop_immediate = state
                .try_borrow()
                .map_err(|_| JsError::Type("Event is already borrowed".into()))?
                .stop_immediate;
            if !stop_immediate {
                invoke_event_listeners(
                    events,
                    target,
                    &event_type,
                    false,
                    &state,
                    event_value,
                    context,
                )?;
            }

            let stopped = state
                .try_borrow()
                .map_err(|_| JsError::Type("Event is already borrowed".into()))?
                .stop_propagation;
            if bubbles && !stopped {
                for current in path.iter().skip(1).copied() {
                    set_event_position(&state, current, 3)?;
                    invoke_event_listeners(
                        events,
                        current,
                        &event_type,
                        false,
                        &state,
                        event_value,
                        context,
                    )?;

                    if state
                        .try_borrow()
                        .map_err(|_| JsError::Type("Event is already borrowed".into()))?
                        .stop_propagation
                    {
                        break;
                    }
                }
            }
        }

        let default_prevented = state
            .try_borrow()
            .map_err(|_| JsError::Type("Event is already borrowed".into()))?
            .default_prevented;

        Ok(JsValue::Boolean(!default_prevented))
    })();

    {
        let mut state = state
            .try_borrow_mut()
            .map_err(|_| JsError::Type("Event is already borrowed".into()))?;
        state.dispatching = false;
        state.current_target = None;
        state.event_phase = 0;
        state.stop_propagation = false;
        state.stop_immediate = false;
    }

    result
}

fn set_event_position(
    state: &Rc<RefCell<DomEventState>>,
    current_target: NodeId,
    event_phase: u8,
) -> Result<(), JsError> {
    let mut state = state
        .try_borrow_mut()
        .map_err(|_| JsError::Type("Event is already borrowed".into()))?;
    state.current_target = Some(current_target);
    state.event_phase = event_phase;
    Ok(())
}

fn remove_event_listener_by_id(
    events: &Rc<EventRegistry>,
    target: NodeId,
    id: u64,
) -> Result<(), JsError> {
    let mut registry = events
        .listeners
        .try_borrow_mut()
        .map_err(|_| JsError::Type("DOM event registry is already borrowed".into()))?;

    let remove_entry = if let Some(listeners) = registry.get_mut(&target) {
        listeners.retain(|listener| listener.id != id);
        listeners.is_empty()
    } else {
        false
    };

    if remove_entry {
        registry.remove(&target);
    }

    Ok(())
}

fn invoke_event_listeners(
    events: &Rc<EventRegistry>,
    target: NodeId,
    event_type: &str,
    capture: bool,
    state: &Rc<RefCell<DomEventState>>,
    event_value: &JsValue,
    context: &mut CallContext<'_>,
) -> Result<(), JsError> {
    let mut invocations = {
        let registry = events
            .listeners
            .try_borrow()
            .map_err(|_| JsError::Type("DOM event registry is already borrowed".into()))?;

        registry
            .get(&target)
            .map(|listeners| {
                listeners
                    .iter()
                    .filter(|listener| {
                        listener.event_type == event_type && listener.capture == capture
                    })
                    .map(|listener| (listener.id, DomEventInvocation::Listener(listener.id)))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    };

    // Event-handler properties behave as non-capture listeners. Sharing the
    // listener ID sequence preserves their order relative to addEventListener.
    if !capture {
        let handlers = events
            .event_handlers
            .try_borrow()
            .map_err(|_| JsError::Type("DOM event handler registry is already borrowed".into()))?;

        if let Some(handler) = handlers.get(&(target, event_type.to_owned())) {
            invocations.push((handler.id, DomEventInvocation::Handler(handler.id)));
        }
    }

    invocations.sort_by_key(|(id, _)| *id);

    for (_, invocation) in invocations {
        if state
            .try_borrow()
            .map_err(|_| JsError::Type("Event is already borrowed".into()))?
            .stop_immediate
        {
            break;
        }

        match invocation {
            DomEventInvocation::Listener(id) => {
                // Re-check the live registry so a removed listener is not invoked.
                let listener = {
                    let registry = events.listeners.try_borrow().map_err(|_| {
                        JsError::Type("DOM event registry is already borrowed".into())
                    })?;

                    registry
                        .get(&target)
                        .and_then(|listeners| listeners.iter().find(|listener| listener.id == id))
                        .cloned()
                };

                let Some(listener) = listener else {
                    continue;
                };

                if listener.once {
                    remove_event_listener_by_id(events, target, id)?;
                }

                context.call_value(listener.callback, vec![event_value.clone()])?;
            }
            DomEventInvocation::Handler(id) => {
                // A handler may have been cleared or replaced by an earlier
                // listener during this same dispatch.
                let callback = {
                    let handlers = events.event_handlers.try_borrow().map_err(|_| {
                        JsError::Type("DOM event handler registry is already borrowed".into())
                    })?;

                    handlers
                        .get(&(target, event_type.to_owned()))
                        .filter(|handler| handler.id == id)
                        .map(|handler| handler.callback.clone())
                };

                let Some(callback) = callback else {
                    continue;
                };

                let result = context.call_value(callback, vec![event_value.clone()])?;
                if result == JsValue::Boolean(false) {
                    let mut event_state = state
                        .try_borrow_mut()
                        .map_err(|_| JsError::Type("Event is already borrowed".into()))?;

                    if event_state.cancelable {
                        event_state.default_prevented = true;
                    }
                }
            }
        }
    }

    Ok(())
}

/// Query represented by a live DOM collection.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum CollectionQuery {
    ChildNodes,
    Children,
    TagName(String),
    ClassName(Vec<String>),
}

/// A cached live collection. Its contents are recalculated on every read.
#[derive(Clone, Debug)]
struct DomCollection {
    environment: Rc<DomEnvironment>,
    root: NodeId,
    query: CollectionQuery,
}

impl HostObject for DomCollection {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn get(&self, property: &str) -> Result<JsValue, JsError> {
        match property {
            "length" => Ok(JsValue::Number(
                collection_node_ids(&self.environment, self.root, &self.query)?.len() as f64,
            )),
            "item" => {
                let collection = self.clone();
                Ok(JsValue::native_function("item", move |arguments| {
                    let Some(index) = optional_index_argument(arguments)? else {
                        return Ok(JsValue::Null);
                    };

                    let nodes = collection_node_ids(
                        &collection.environment,
                        collection.root,
                        &collection.query,
                    )?;

                    match nodes.get(index).copied() {
                        Some(id) => wrap_node(&collection.environment, id),
                        None => Ok(JsValue::Null),
                    }
                }))
            }
            _ => {
                let Ok(index) = property.parse::<usize>() else {
                    return Ok(JsValue::Undefined);
                };

                if index.to_string() != property {
                    return Ok(JsValue::Undefined);
                }

                let nodes = collection_node_ids(&self.environment, self.root, &self.query)?;

                match nodes.get(index).copied() {
                    Some(id) => wrap_node(&self.environment, id),
                    None => Ok(JsValue::Undefined),
                }
            }
        }
    }

    fn set(&self, property: &str, _value: JsValue) -> Result<(), JsError> {
        Err(JsError::Type(format!(
            "DOM collection property '{property}' is read-only"
        )))
    }

    fn iterable_values(&self) -> Result<Option<Vec<JsValue>>, JsError> {
        let ids = collection_node_ids(&self.environment, self.root, &self.query)?;
        let values = ids
            .into_iter()
            .map(|id| wrap_node(&self.environment, id))
            .collect::<Result<Vec<_>, _>>()?;

        Ok(Some(values))
    }
}

/// A querySelectorAll result is a snapshot, not a live DOM collection.
#[derive(Debug, Clone)]
struct StaticDomNodeList {
    environment: Rc<DomEnvironment>,
    nodes: Vec<NodeId>,
}

impl HostObject for StaticDomNodeList {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn get(&self, property: &str) -> Result<JsValue, JsError> {
        match property {
            "length" => Ok(JsValue::Number(self.nodes.len() as f64)),
            "item" => {
                let list = self.clone();
                Ok(JsValue::native_function("item", move |arguments| {
                    let Some(index) = optional_index_argument(arguments)? else {
                        return Ok(JsValue::Null);
                    };

                    match list.nodes.get(index).copied() {
                        Some(id) => wrap_node(&list.environment, id),
                        None => Ok(JsValue::Null),
                    }
                }))
            }
            _ => {
                let Ok(index) = property.parse::<usize>() else {
                    return Ok(JsValue::Undefined);
                };

                if index.to_string() != property {
                    return Ok(JsValue::Undefined);
                }

                match self.nodes.get(index).copied() {
                    Some(id) => wrap_node(&self.environment, id),
                    None => Ok(JsValue::Undefined),
                }
            }
        }
    }

    fn set(&self, property: &str, _value: JsValue) -> Result<(), JsError> {
        Err(JsError::Type(format!(
            "NodeList property '{property}' is read-only"
        )))
    }

    fn iterable_values(&self) -> Result<Option<Vec<JsValue>>, JsError> {
        let values = self
            .nodes
            .iter()
            .copied()
            .map(|id| wrap_node(&self.environment, id))
            .collect::<Result<Vec<_>, _>>()?;

        Ok(Some(values))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SimpleAttributeOperator {
    Exists,
    Equals,
    Includes,
    DashMatch,
    Prefix,
    Suffix,
    Substring,
}

#[derive(Debug, Clone)]
struct SimpleAttributeSelector {
    name: String,
    operator: SimpleAttributeOperator,
    value: Option<String>,
    case_insensitive: bool,
}

#[derive(Debug, Clone)]
struct SimpleSelector {
    tag_name: Option<String>,
    ids: Vec<String>,
    classes: Vec<String>,
    attributes: Vec<SimpleAttributeSelector>,
}

#[derive(Debug, Clone)]
struct SelectorChain {
    // Ordered from the outermost ancestor selector to the target selector.
    parts: Vec<SimpleSelector>,
}

fn selector_name_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || matches!(byte, b'_' | b'-')
}

fn selector_name_continue(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')
}

fn consume_selector_name(bytes: &[u8], position: &mut usize) -> Option<String> {
    let start = *position;
    let first = *bytes.get(*position)?;

    if !selector_name_start(first) {
        return None;
    }

    *position += 1;

    while bytes
        .get(*position)
        .copied()
        .is_some_and(selector_name_continue)
    {
        *position += 1;
    }

    String::from_utf8(bytes[start..*position].to_vec()).ok()
}

fn skip_selector_whitespace(bytes: &[u8], position: &mut usize) {
    while bytes
        .get(*position)
        .copied()
        .is_some_and(|byte| byte.is_ascii_whitespace())
    {
        *position += 1;
    }
}

fn consume_attribute_selector(
    bytes: &[u8],
    position: &mut usize,
) -> Option<SimpleAttributeSelector> {
    if bytes.get(*position) != Some(&b'[') {
        return None;
    }

    *position += 1;
    skip_selector_whitespace(bytes, position);

    let name = consume_selector_name(bytes, position)?;
    skip_selector_whitespace(bytes, position);

    let (operator, value) = if bytes.get(*position) == Some(&b']') {
        (SimpleAttributeOperator::Exists, None)
    } else {
        let remaining = bytes.get(*position..)?;
        let (operator, operator_length) = if remaining.starts_with(b"~=") {
            (SimpleAttributeOperator::Includes, 2)
        } else if remaining.starts_with(b"|=") {
            (SimpleAttributeOperator::DashMatch, 2)
        } else if remaining.starts_with(b"^=") {
            (SimpleAttributeOperator::Prefix, 2)
        } else if remaining.starts_with(b"$=") {
            (SimpleAttributeOperator::Suffix, 2)
        } else if remaining.starts_with(b"*=") {
            (SimpleAttributeOperator::Substring, 2)
        } else if remaining.starts_with(b"=") {
            (SimpleAttributeOperator::Equals, 1)
        } else {
            return None;
        };

        *position += operator_length;
        skip_selector_whitespace(bytes, position);

        let first = *bytes.get(*position)?;
        let value = if matches!(first, b'\'' | b'"') {
            *position += 1;
            let mut value = Vec::new();
            let mut closed = false;

            while let Some(byte) = bytes.get(*position).copied() {
                if byte == first {
                    *position += 1;
                    closed = true;
                    break;
                }

                if byte == b'\\' {
                    *position += 1;
                    value.push(*bytes.get(*position)?);
                    *position += 1;
                } else {
                    value.push(byte);
                    *position += 1;
                }
            }

            if !closed {
                return None;
            }

            String::from_utf8(value).ok()?
        } else {
            let start = *position;

            while let Some(byte) = bytes.get(*position).copied() {
                if byte.is_ascii_whitespace() || byte == b']' {
                    break;
                }
                *position += 1;
            }

            if start == *position {
                return None;
            }

            String::from_utf8(bytes[start..*position].to_vec()).ok()?
        };

        skip_selector_whitespace(bytes, position);
        (operator, Some(value))
    };

    let mut case_insensitive = false;
    if let Some(flag) = bytes.get(*position).copied() {
        if matches!(flag, b'i' | b'I' | b's' | b'S') {
            case_insensitive = matches!(flag, b'i' | b'I');
            *position += 1;
            skip_selector_whitespace(bytes, position);
        }
    }

    if bytes.get(*position) != Some(&b']') {
        return None;
    }
    *position += 1;

    Some(SimpleAttributeSelector {
        name,
        operator,
        value,
        case_insensitive,
    })
}

/// Supports type, universal, ID, class, and attribute selectors, compound
/// selectors, descendant combinators, and comma-separated selector lists.
/// Other combinators and pseudo-selectors are rejected.
fn parse_simple_selector_list(selector: &str) -> Result<Vec<SelectorChain>, JsError> {
    let invalid = || JsError::Type(format!("Invalid or unsupported CSS selector: '{selector}'"));

    if selector.trim().is_empty() {
        return Err(invalid());
    }

    let mut selectors = Vec::new();

    for group in selector.split(',') {
        let group = group.trim();
        let bytes = group.as_bytes();

        if bytes.is_empty() {
            return Err(invalid());
        }

        let mut position = 0;
        let mut parts = Vec::new();

        while position < bytes.len() {
            let tag_name = if bytes[position] == b'*' {
                position += 1;
                Some("*".to_owned())
            } else if selector_name_start(bytes[position]) {
                Some(consume_selector_name(bytes, &mut position).ok_or_else(invalid)?)
            } else {
                None
            };

            let mut ids = Vec::new();
            let mut classes = Vec::new();
            let mut attributes = Vec::new();

            while position < bytes.len() && !bytes[position].is_ascii_whitespace() {
                match bytes[position] {
                    b'#' | b'.' => {
                        let marker = bytes[position];
                        position += 1;
                        let name =
                            consume_selector_name(bytes, &mut position).ok_or_else(invalid)?;

                        match marker {
                            b'#' => ids.push(name),
                            b'.' => classes.push(name),
                            _ => return Err(invalid()),
                        }
                    }
                    b'[' => {
                        attributes.push(
                            consume_attribute_selector(bytes, &mut position).ok_or_else(invalid)?,
                        );
                    }
                    _ => return Err(invalid()),
                }
            }

            if tag_name.is_none() && ids.is_empty() && classes.is_empty() && attributes.is_empty() {
                return Err(invalid());
            }

            parts.push(SimpleSelector {
                tag_name,
                ids,
                classes,
                attributes,
            });

            if position < bytes.len() {
                // Whitespace between compounds is the descendant combinator.
                skip_selector_whitespace(bytes, &mut position);

                // Reject trailing whitespace and unsupported combinators.
                if position == bytes.len() {
                    return Err(invalid());
                }
            }
        }

        if parts.is_empty() {
            return Err(invalid());
        }

        selectors.push(SelectorChain { parts });
    }

    Ok(selectors)
}

fn matches_simple_selector(
    document: &Document,
    id: NodeId,
    selector: &SimpleSelector,
) -> Result<bool, JsError> {
    let Some(element) = document.get(id).and_then(|node| node.element()) else {
        return Ok(false);
    };

    if let Some(tag_name) = &selector.tag_name {
        if tag_name != "*" {
            let matches_tag = if element.namespace == ElementNamespace::Html {
                element.tag_name.eq_ignore_ascii_case(tag_name)
            } else {
                element.tag_name == *tag_name
            };

            if !matches_tag {
                return Ok(false);
            }
        }
    }

    for expected_id in &selector.ids {
        let actual_id = document.get_attribute(id, "id").map_err(dom_error)?;

        if actual_id != Some(expected_id.as_str()) {
            return Ok(false);
        }
    }

    if !selector.classes.is_empty() {
        let class_attribute = document
            .get_attribute(id, "class")
            .map_err(dom_error)?
            .unwrap_or("");
        let actual_classes = class_tokens(class_attribute);

        if !selector
            .classes
            .iter()
            .all(|expected| actual_classes.iter().any(|actual| actual == expected))
        {
            return Ok(false);
        }
    }

    for attribute_selector in &selector.attributes {
        let actual = element
            .attributes
            .iter()
            .find(|attribute| {
                if element.namespace == katz_dom::ElementNamespace::Html {
                    attribute
                        .name
                        .eq_ignore_ascii_case(&attribute_selector.name)
                } else {
                    attribute.name == attribute_selector.name
                }
            })
            .map(|attribute| attribute.value.as_str());

        let Some(actual) = actual else {
            return Ok(false);
        };

        if attribute_selector.operator == SimpleAttributeOperator::Exists {
            continue;
        }

        let Some(expected) = attribute_selector.value.as_deref() else {
            return Ok(false);
        };

        let actual = if attribute_selector.case_insensitive {
            actual.to_ascii_lowercase()
        } else {
            actual.to_owned()
        };
        let expected = if attribute_selector.case_insensitive {
            expected.to_ascii_lowercase()
        } else {
            expected.to_owned()
        };

        let matches = match attribute_selector.operator {
            SimpleAttributeOperator::Exists => true,
            SimpleAttributeOperator::Equals => actual == expected,
            SimpleAttributeOperator::Includes => actual
                .split_ascii_whitespace()
                .any(|token| token == expected.as_str()),
            SimpleAttributeOperator::DashMatch => {
                actual == expected
                    || actual
                        .strip_prefix(&expected)
                        .is_some_and(|tail| tail.starts_with('-'))
            }
            SimpleAttributeOperator::Prefix => actual.starts_with(&expected),
            SimpleAttributeOperator::Suffix => actual.ends_with(&expected),
            SimpleAttributeOperator::Substring => actual.contains(&expected),
        };

        if !matches {
            return Ok(false);
        }
    }

    Ok(true)
}

fn matches_selector_chain(
    document: &Document,
    id: NodeId,
    selector: &SelectorChain,
) -> Result<bool, JsError> {
    let Some(target_selector) = selector.parts.last() else {
        return Ok(false);
    };

    if !matches_simple_selector(document, id, target_selector)? {
        return Ok(false);
    }

    // Work backwards: each preceding selector must match some ancestor
    // of the previously matched element. Ancestors may be skipped.
    let mut ancestor_id = document.get(id).and_then(|node| node.parent());

    for expected_ancestor in selector.parts[..selector.parts.len() - 1].iter().rev() {
        let mut found = false;

        while let Some(candidate_id) = ancestor_id {
            let candidate = document
                .get(candidate_id)
                .ok_or_else(|| JsError::Type("Invalid DOM selector ancestor".into()))?;

            ancestor_id = candidate.parent();

            if matches_simple_selector(document, candidate_id, expected_ancestor)? {
                found = true;
                break;
            }
        }

        if !found {
            return Ok(false);
        }
    }

    Ok(true)
}

fn query_selector_node_ids(
    environment: &Rc<DomEnvironment>,
    root: NodeId,
    selector: &str,
) -> Result<Vec<NodeId>, JsError> {
    let selectors = parse_simple_selector_list(selector)?;
    let document = borrow_document(environment)?;

    let root_node = document
        .get(root)
        .ok_or_else(|| JsError::Type("Invalid querySelectorAll root".into()))?;

    // querySelectorAll searches descendants, not the root element itself.
    let mut pending = root_node
        .children()
        .iter()
        .rev()
        .copied()
        .collect::<Vec<_>>();
    let mut matches = Vec::new();

    while let Some(id) = pending.pop() {
        let node = document
            .get(id)
            .ok_or_else(|| JsError::Type("Invalid DOM descendant".into()))?;

        if node.element().is_some() {
            for candidate in &selectors {
                if matches_selector_chain(&document, id, candidate)? {
                    matches.push(id);
                    break;
                }
            }
        }

        pending.extend(node.children().iter().rev().copied());
    }

    Ok(matches)
}

fn wrap_collection(
    environment: &Rc<DomEnvironment>,
    root: NodeId,
    query: CollectionQuery,
) -> Result<JsValue, JsError> {
    let mut collections = environment
        .collections
        .try_borrow_mut()
        .map_err(|_| JsError::Type("DOM collection registry is already borrowed".into()))?;

    let key = (root, query.clone());

    if let Some(existing) = collections.get(&key).and_then(Weak::upgrade) {
        return Ok(JsValue::HostObject(existing));
    }

    let collection = Rc::new(DomCollection {
        environment: environment.clone(),
        root,
        query,
    });

    collections.insert(key, Rc::downgrade(&collection));
    Ok(JsValue::HostObject(collection))
}

fn optional_index_argument(arguments: &[JsValue]) -> Result<Option<usize>, JsError> {
    let Some(value) = arguments.first() else {
        return Ok(None);
    };

    if matches!(value, JsValue::Null | JsValue::Undefined) {
        return Ok(None);
    }

    let number = value.to_number();
    if !number.is_finite() || number < 0.0 {
        return Ok(None);
    }

    let integer = number.trunc();
    if integer >= usize::MAX as f64 {
        return Ok(None);
    }

    Ok(Some(integer as usize))
}

fn class_tokens(value: &str) -> Vec<String> {
    value
        .split(is_html_space)
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
        .collect()
}

fn is_html_space(character: char) -> bool {
    matches!(character, '\t' | '\n' | '\u{000C}' | '\r' | ' ')
}

fn collection_node_ids(
    environment: &Rc<DomEnvironment>,
    root: NodeId,
    query: &CollectionQuery,
) -> Result<Vec<NodeId>, JsError> {
    let document = borrow_document(environment)?;
    let root_node = document
        .get(root)
        .ok_or_else(|| JsError::Type("Invalid DOM collection root".into()))?;

    match query {
        CollectionQuery::ChildNodes => return Ok(root_node.children().to_vec()),
        CollectionQuery::Children => {
            return Ok(root_node
                .children()
                .iter()
                .copied()
                .filter(|id| {
                    document
                        .get(*id)
                        .is_some_and(|node| node.element().is_some())
                })
                .collect());
        }
        CollectionQuery::TagName(_) | CollectionQuery::ClassName(_) => {}
    }

    let mut pending = root_node
        .children()
        .iter()
        .rev()
        .copied()
        .collect::<Vec<_>>();
    let mut matches = Vec::new();

    while let Some(current) = pending.pop() {
        let node = document
            .get(current)
            .ok_or_else(|| JsError::Type("Invalid DOM collection child".into()))?;

        let matched = match query {
            CollectionQuery::ChildNodes | CollectionQuery::Children => false,
            CollectionQuery::TagName(wanted) => node.element().is_some_and(|element| {
                wanted == "*"
                    || if element.namespace == ElementNamespace::Html {
                        element.tag_name.eq_ignore_ascii_case(wanted)
                    } else {
                        element.tag_name == *wanted
                    }
            }),
            CollectionQuery::ClassName(wanted) => {
                if wanted.is_empty() {
                    false
                } else {
                    node.element().is_some_and(|element| {
                        let Some(attribute) = element
                            .attributes
                            .iter()
                            .find(|attribute| attribute.name == "class")
                        else {
                            return false;
                        };

                        let present = attribute.value.split(is_html_space).collect::<Vec<_>>();

                        wanted
                            .iter()
                            .all(|class_name| present.contains(&class_name.as_str()))
                    })
                }
            }
        };

        if matched {
            matches.push(current);
        }

        pending.extend(node.children().iter().rev().copied());
    }

    Ok(matches)
}

fn parent_element_id(
    environment: &Rc<DomEnvironment>,
    id: NodeId,
) -> Result<Option<NodeId>, JsError> {
    let document = borrow_document(environment)?;
    let node = document
        .get(id)
        .ok_or_else(|| JsError::Type("Invalid DOM node".into()))?;

    let Some(parent) = node.parent() else {
        return Ok(None);
    };

    let is_element = document
        .get(parent)
        .is_some_and(|parent_node| parent_node.element().is_some());

    Ok(is_element.then_some(parent))
}

fn sibling_id(
    environment: &Rc<DomEnvironment>,
    id: NodeId,
    next: bool,
) -> Result<Option<NodeId>, JsError> {
    let document = borrow_document(environment)?;
    let node = document
        .get(id)
        .ok_or_else(|| JsError::Type("Invalid DOM node".into()))?;

    let Some(parent) = node.parent() else {
        return Ok(None);
    };

    let siblings = document
        .get(parent)
        .ok_or_else(|| JsError::Type("Invalid DOM parent".into()))?
        .children();

    let position = siblings
        .iter()
        .position(|sibling| *sibling == id)
        .ok_or_else(|| JsError::Type("DOM parent-child relationship is inconsistent".into()))?;

    let sibling_position = if next {
        position.checked_add(1)
    } else {
        position.checked_sub(1)
    };

    Ok(sibling_position.and_then(|index| siblings.get(index).copied()))
}

fn borrow_document(environment: &Rc<DomEnvironment>) -> Result<Ref<'_, Document>, JsError> {
    environment
        .document
        .try_borrow()
        .map_err(|_| JsError::Type("DOM document is already mutably borrowed".into()))
}

fn borrow_document_mut(environment: &Rc<DomEnvironment>) -> Result<RefMut<'_, Document>, JsError> {
    environment
        .document
        .try_borrow_mut()
        .map_err(|_| JsError::Type("DOM document is already borrowed".into()))
}

fn wrap_node(environment: &Rc<DomEnvironment>, id: NodeId) -> Result<JsValue, JsError> {
    let mut nodes = environment
        .nodes
        .try_borrow_mut()
        .map_err(|_| JsError::Type("DOM node registry is already borrowed".into()))?;

    if let Some(existing) = nodes.get(&id).and_then(Weak::upgrade) {
        return Ok(JsValue::HostObject(existing));
    }

    let node = Rc::new(DomNode {
        environment: environment.clone(),
        id,
        prototype_override: RefCell::new(None),
        properties: Rc::new(RefCell::new(DomNodeProperties::default())),
        style: Rc::new(RefCell::new(None)),
    });
    nodes.insert(id, Rc::downgrade(&node));
    Ok(JsValue::HostObject(node))
}

fn node_id_from_value(
    value: &JsValue,
    environment: &Rc<DomEnvironment>,
) -> Result<NodeId, JsError> {
    let JsValue::HostObject(host) = value else {
        return Err(JsError::Type("Expected a DOM Node object".into()));
    };

    let node = host
        .as_any()
        .downcast_ref::<DomNode>()
        .filter(|node| Rc::ptr_eq(&node.environment, environment))
        .ok_or_else(|| JsError::Type("Node belongs to a different DOM document".into()))?;

    Ok(node.id)
}

fn node_type(kind: &NodeKind) -> u8 {
    match kind {
        NodeKind::Element(_) => 1,
        NodeKind::Text(_) => 3,
        NodeKind::ProcessingInstruction { .. } => 7,
        NodeKind::Comment(_) => 8,
        NodeKind::Document => 9,
        NodeKind::DocumentType { .. } => 10,
        NodeKind::DocumentFragment => 11,
    }
}

fn node_name(kind: &NodeKind) -> String {
    match kind {
        NodeKind::Document => "#document".into(),
        NodeKind::DocumentFragment => "#document-fragment".into(),
        NodeKind::DocumentType { name, .. } => name.clone(),
        NodeKind::Element(element) if element.namespace == ElementNamespace::Html => {
            element.tag_name.to_ascii_uppercase()
        }
        NodeKind::Element(element) => element.tag_name.clone(),
        NodeKind::Text(_) => "#text".into(),
        NodeKind::Comment(_) => "#comment".into(),
        NodeKind::ProcessingInstruction { target, .. } => target.clone(),
    }
}

fn character_data_value(kind: &NodeKind) -> JsValue {
    match kind {
        NodeKind::Text(value) | NodeKind::Comment(value) => JsValue::String(value.clone()),
        NodeKind::ProcessingInstruction { data, .. } => JsValue::String(data.clone()),
        _ => JsValue::Null,
    }
}

fn node_text_content(environment: &Rc<DomEnvironment>, id: NodeId) -> Result<JsValue, JsError> {
    let document = borrow_document(environment)?;
    let node = document
        .get(id)
        .ok_or_else(|| JsError::Type("Invalid DOM node".into()))?;

    match node.kind() {
        NodeKind::Document | NodeKind::DocumentType { .. } => Ok(JsValue::Null),
        NodeKind::Text(value) | NodeKind::Comment(value) => Ok(JsValue::String(value.clone())),
        NodeKind::ProcessingInstruction { data, .. } => Ok(JsValue::String(data.clone())),
        NodeKind::Element(_) | NodeKind::DocumentFragment => {
            let content_root = node.template_contents().unwrap_or(id);
            let mut pending = document
                .get(content_root)
                .ok_or_else(|| JsError::Type("Invalid template contents".into()))?
                .children()
                .iter()
                .rev()
                .copied()
                .collect::<Vec<_>>();
            let mut output = String::new();

            while let Some(current) = pending.pop() {
                let current_node = document
                    .get(current)
                    .ok_or_else(|| JsError::Type("Invalid DOM child".into()))?;

                match current_node.kind() {
                    NodeKind::Text(value) => output.push_str(value),
                    NodeKind::Element(_) | NodeKind::DocumentFragment => {
                        let child_root = current_node.template_contents().unwrap_or(current);
                        pending.extend(
                            document
                                .get(child_root)
                                .ok_or_else(|| JsError::Type("Invalid DOM child".into()))?
                                .children()
                                .iter()
                                .rev()
                                .copied(),
                        );
                    }
                    _ => {}
                }
            }

            Ok(JsValue::String(output))
        }
    }
}

fn set_text_content(
    environment: &Rc<DomEnvironment>,
    id: NodeId,
    value: String,
) -> Result<(), JsError> {
    let (kind, content_root) = {
        let document = borrow_document(environment)?;
        let node = document
            .get(id)
            .ok_or_else(|| JsError::Type("Invalid DOM node".into()))?;
        (node.kind().clone(), node.template_contents().unwrap_or(id))
    };

    match kind {
        NodeKind::Text(old) | NodeKind::Comment(old) => {
            if old == value {
                return Ok(());
            }
            borrow_document_mut(environment)?
                .set_character_data(id, value)
                .map_err(dom_error)?;
            queue_character_data_mutation(environment, id, old);
            Ok(())
        }
        NodeKind::ProcessingInstruction { data: old, .. } => {
            if old == value {
                return Ok(());
            }
            borrow_document_mut(environment)?
                .set_character_data(id, value)
                .map_err(dom_error)?;
            queue_character_data_mutation(environment, id, old);
            Ok(())
        }
        NodeKind::Element(_) | NodeKind::DocumentFragment => {
            let mut document = borrow_document_mut(environment)?;
            let children = document
                .get(content_root)
                .ok_or_else(|| JsError::Type("Invalid DOM content container".into()))?
                .children()
                .to_vec();

            for child in &children {
                document
                    .remove_child(content_root, *child)
                    .map_err(dom_error)?;
            }

            let mut added = Vec::new();
            if !value.is_empty() {
                let text = document.create_text(value);
                document
                    .append_child(content_root, text)
                    .map_err(dom_error)?;
                added.push(text);
            }

            drop(document);
            queue_child_list_mutation(environment, content_root, added, children);
            Ok(())
        }
        NodeKind::Document | NodeKind::DocumentType { .. } => Ok(()),
    }
}

fn find_element_by_tag(
    environment: &Rc<DomEnvironment>,
    root: NodeId,
    wanted: &str,
) -> Result<Option<NodeId>, JsError> {
    let document = borrow_document(environment)?;
    let root_node = document
        .get(root)
        .ok_or_else(|| JsError::Type("Invalid DOM root".into()))?;
    let mut pending = root_node
        .children()
        .iter()
        .rev()
        .copied()
        .collect::<Vec<_>>();

    while let Some(current) = pending.pop() {
        let node = document
            .get(current)
            .ok_or_else(|| JsError::Type("Invalid DOM child".into()))?;

        if node
            .element()
            .is_some_and(|element| element.tag_name.eq_ignore_ascii_case(wanted))
        {
            return Ok(Some(current));
        }

        pending.extend(node.children().iter().rev().copied());
    }

    Ok(None)
}

fn find_element_by_id(
    environment: &Rc<DomEnvironment>,
    wanted: &str,
) -> Result<Option<NodeId>, JsError> {
    if wanted.is_empty() {
        return Ok(None);
    }

    let document = borrow_document(environment)?;
    let root_node = document
        .get(document.root())
        .ok_or_else(|| JsError::Type("Invalid document root".into()))?;
    let mut pending = root_node
        .children()
        .iter()
        .rev()
        .copied()
        .collect::<Vec<_>>();

    while let Some(current) = pending.pop() {
        let node = document
            .get(current)
            .ok_or_else(|| JsError::Type("Invalid DOM child".into()))?;

        if node.element().is_some_and(|element| {
            element
                .attributes
                .iter()
                .any(|attribute| attribute.name == "id" && attribute.value == wanted)
        }) {
            return Ok(Some(current));
        }

        pending.extend(node.children().iter().rev().copied());
    }

    Ok(None)
}

fn read_attribute(
    environment: &Rc<DomEnvironment>,
    id: NodeId,
    name: &str,
) -> Result<Option<String>, JsError> {
    let document = borrow_document(environment)?;
    let name = normalize_attribute_name(&document, id, name)?;
    Ok(document
        .get_attribute(id, &name)
        .map_err(dom_error)?
        .map(str::to_owned))
}

fn normalize_attribute_name(
    document: &Document,
    id: NodeId,
    name: &str,
) -> Result<String, JsError> {
    let node = document
        .get(id)
        .ok_or_else(|| JsError::Type("Invalid DOM element".into()))?;

    match node.element() {
        Some(element) if element.namespace == ElementNamespace::Html => {
            Ok(name.to_ascii_lowercase())
        }
        Some(_) => Ok(name.to_owned()),
        None => Err(JsError::Type(
            "Attribute operation requires an Element".into(),
        )),
    }
}

fn required_argument<'a>(
    arguments: &'a [JsValue],
    index: usize,
    method: &str,
) -> Result<&'a JsValue, JsError> {
    arguments
        .get(index)
        .ok_or_else(|| JsError::Type(format!("{method} requires argument {}", index + 1)))
}

fn argument_string(arguments: &[JsValue], index: usize, method: &str) -> Result<String, JsError> {
    Ok(required_argument(arguments, index, method)?.to_js_string())
}

fn dom_error(error: DomError) -> JsError {
    JsError::Type(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    type DelayedScriptCompletion =
        std::sync::Arc<std::sync::Mutex<Option<ScriptResourceCompletion>>>;
    type DelayedScriptRequests = Rc<RefCell<Vec<ScriptResourceRequest>>>;

    #[derive(Debug)]
    struct FakeScriptResourceLoader {
        resources: HashMap<String, ScriptResourceResponse>,
        requests: Rc<RefCell<Vec<ScriptResourceRequest>>>,
        cors_validated: bool,
        fetch_options: Rc<RefCell<Vec<ScriptResourceFetchOptions>>>,
    }

    impl ScriptResourceLoader for FakeScriptResourceLoader {
        fn load(
            &self,
            request: &ScriptResourceRequest,
        ) -> Result<ScriptResourceResponse, ScriptResourceError> {
            self.requests.borrow_mut().push(request.clone());

            self.resources
                .get(&request.src)
                .cloned()
                .ok_or_else(|| ScriptResourceError::NotFound(request.src.clone()))
        }

        fn load_with_options(
            &self,
            request: &ScriptResourceRequest,
            _options: &ScriptResourceFetchOptions,
        ) -> Result<ScriptResourceFetchResponse, ScriptResourceError> {
            self.fetch_options.borrow_mut().push(*_options);

            Ok(ScriptResourceFetchResponse {
                response: self.load(request)?,
                cors_validated: self.cors_validated,
            })
        }

        fn start_load_with_options(
            &self,
            request: &ScriptResourceRequest,
            options: &ScriptResourceFetchOptions,
            completion: ScriptResourceFetchCompletion,
        ) -> Result<(), ScriptResourceError> {
            completion(self.load_with_options(request, options));
            Ok(())
        }
    }

    fn fake_resource_loader(
        resources: impl IntoIterator<Item = (String, ScriptResourceResponse)>,
    ) -> (
        Rc<FakeScriptResourceLoader>,
        Rc<RefCell<Vec<ScriptResourceRequest>>>,
    ) {
        fake_resource_loader_with_cors(resources, false)
    }

    fn fake_resource_loader_with_cors(
        resources: impl IntoIterator<Item = (String, ScriptResourceResponse)>,
        cors_validated: bool,
    ) -> (
        Rc<FakeScriptResourceLoader>,
        Rc<RefCell<Vec<ScriptResourceRequest>>>,
    ) {
        let requests = Rc::new(RefCell::new(Vec::new()));
        let loader = Rc::new(FakeScriptResourceLoader {
            resources: resources.into_iter().collect(),
            requests: Rc::clone(&requests),
            cors_validated,
            fetch_options: Rc::new(RefCell::new(Vec::new())),
        });

        (loader, requests)
    }

    fn fake_script_response(body: &str, content_type: &str) -> ScriptResourceResponse {
        ScriptResourceResponse {
            body: body.to_owned(),
            content_type: content_type.to_owned(),
            final_url: None,
        }
    }

    fn test_sri_token(algorithm: &str, bytes: &[u8]) -> String {
        use base64::Engine as _;
        use sha2::Digest as _;

        let digest = match algorithm {
            "sha256" => {
                base64::engine::general_purpose::STANDARD.encode(sha2::Sha256::digest(bytes))
            }
            "sha384" => {
                base64::engine::general_purpose::STANDARD.encode(sha2::Sha384::digest(bytes))
            }
            "sha512" => {
                base64::engine::general_purpose::STANDARD.encode(sha2::Sha512::digest(bytes))
            }
            _ => panic!("unsupported test algorithm: {algorithm}"),
        };

        format!("{algorithm}-{digest}")
    }

    #[test]
    fn resource_requests_use_document_origin_not_base_url() {
        assert_eq!(
            serialized_document_origin(Some("https://Example.test:443/page/index.html")),
            "https://example.test",
        );
        assert_eq!(
            serialized_document_origin(Some("http://example.test:8080/page")),
            "http://example.test:8080",
        );
        assert_eq!(serialized_document_origin(None), "null");
        assert_eq!(
            serialized_document_origin(Some("katz-inline://document/page")),
            "null",
        );
    }

    #[test]
    fn script_crossorigin_attributes_select_fetch_mode_and_credentials() {
        let no_cors_include = ScriptResourceFetchOptions {
            mode: ScriptResourceRequestMode::NoCors,
            credentials_mode: ScriptResourceCredentialsMode::Include,
        };
        let cors_same_origin = ScriptResourceFetchOptions {
            mode: ScriptResourceRequestMode::Cors,
            credentials_mode: ScriptResourceCredentialsMode::SameOrigin,
        };
        let cors_include = ScriptResourceFetchOptions {
            mode: ScriptResourceRequestMode::Cors,
            credentials_mode: ScriptResourceCredentialsMode::Include,
        };

        assert_eq!(script_resource_fetch_options(None, false), no_cors_include);
        assert_eq!(
            script_resource_fetch_options(Some(""), false),
            cors_same_origin
        );
        assert_eq!(
            script_resource_fetch_options(Some("anonymous"), false),
            cors_same_origin
        );
        assert_eq!(
            script_resource_fetch_options(Some("invalid-value"), false),
            cors_same_origin
        );
        assert_eq!(
            script_resource_fetch_options(Some("use-credentials"), false),
            cors_include
        );

        assert_eq!(script_resource_fetch_options(None, true), cors_same_origin);
        assert_eq!(
            script_resource_fetch_options(Some("anonymous"), true),
            cors_same_origin
        );
        assert_eq!(
            script_resource_fetch_options(Some("invalid-value"), true),
            cors_same_origin
        );
        assert_eq!(
            script_resource_fetch_options(Some("use-credentials"), true),
            cors_include
        );
    }

    #[test]
    fn cross_origin_script_fetch_requires_explicit_cors_approval() {
        let response = fake_script_response("console.log('cors');", "text/javascript");
        let document_url = "https://page.example.test/index.html";
        let requested_url = "https://cdn.example.test/script.js";
        let options = script_resource_fetch_options(Some("anonymous"), false);

        let error = verify_script_resource_response(
            &response,
            &options,
            false,
            Some(requested_url),
            Some(document_url),
            None,
        )
        .expect_err("cross-origin response without CORS approval must fail");

        assert!(
            format!("{error:?}").contains("CORS validation"),
            "unexpected error: {error:?}",
        );

        verify_script_resource_response(
            &response,
            &options,
            true,
            Some(requested_url),
            Some(document_url),
            None,
        )
        .expect("explicitly approved cross-origin response should pass");
    }

    #[test]
    fn redirected_cross_origin_script_response_requires_cors_approval() {
        let mut response = fake_script_response("console.log('redirect');", "text/javascript");
        response.final_url = Some("https://cdn.example.test/final.js".to_owned());

        let options = script_resource_fetch_options(Some("anonymous"), false);
        let document_url = "https://page.example.test/index.html";
        let requested_url = "https://page.example.test/redirect.js";

        assert!(
            verify_script_resource_response(
                &response,
                &options,
                false,
                Some(requested_url),
                Some(document_url),
                None,
            )
            .is_err(),
            "a cross-origin final response URL must require CORS approval",
        );

        verify_script_resource_response(
            &response,
            &options,
            true,
            Some(requested_url),
            Some(document_url),
            None,
        )
        .expect("approved redirected response should pass");
    }

    #[test]
    fn cross_origin_sri_without_cors_mode_is_rejected() {
        let body = "console.log('integrity');";
        let response = fake_script_response(body, "text/javascript");
        let metadata = test_sri_token("sha256", body.as_bytes());
        let options = script_resource_fetch_options(None, false);

        let error = verify_script_resource_response(
            &response,
            &options,
            false,
            Some("https://cdn.example.test/script.js"),
            Some("https://page.example.test/index.html"),
            Some(&metadata),
        )
        .expect_err("cross-origin SRI without CORS mode must fail");

        assert!(
            format!("{error:?}").contains("requires CORS mode"),
            "unexpected error: {error:?}",
        );
    }

    struct DelayedScriptResourceLoader {
        requests: Rc<RefCell<Vec<ScriptResourceRequest>>>,
        completion: std::sync::Arc<std::sync::Mutex<Option<ScriptResourceCompletion>>>,
    }

    impl std::fmt::Debug for DelayedScriptResourceLoader {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter
                .debug_struct("DelayedScriptResourceLoader")
                .field("requests", &self.requests)
                .finish_non_exhaustive()
        }
    }

    impl ScriptResourceLoader for DelayedScriptResourceLoader {
        fn load(
            &self,
            request: &ScriptResourceRequest,
        ) -> Result<ScriptResourceResponse, ScriptResourceError> {
            Err(ScriptResourceError::NotFound(request.src.clone()))
        }

        fn start_load(
            &self,
            request: &ScriptResourceRequest,
            completion: ScriptResourceCompletion,
        ) -> Result<(), ScriptResourceError> {
            self.requests.borrow_mut().push(request.clone());

            let mut pending = self.completion.lock().expect("completion lock poisoned");
            assert!(pending.is_none(), "delayed test loader accepts one request");
            *pending = Some(completion);

            Ok(())
        }
    }

    fn delayed_resource_loader() -> (
        Rc<DelayedScriptResourceLoader>,
        DelayedScriptCompletion,
        DelayedScriptRequests,
    ) {
        let requests = Rc::new(RefCell::new(Vec::new()));
        let completion = std::sync::Arc::new(std::sync::Mutex::new(None));

        let loader = Rc::new(DelayedScriptResourceLoader {
            requests: Rc::clone(&requests),
            completion: std::sync::Arc::clone(&completion),
        });

        (loader, completion, requests)
    }

    #[test]
    fn host_dispatched_events_bubble_and_report_prevent_default() {
        let engine = KatzEngine::new();
        let mut browser = engine.new_dom_runtime().unwrap();

        browser
            .evaluate(
                r#"
                let parent = document.createElement("div");
                let target = document.createElement("button");
                parent.appendChild(target);
                document.appendChild(parent);

                let log = "";

                parent.addEventListener("mousedown", function(event) {
                    log = log + "capture,";
                }, true);

                target.addEventListener("mousedown", function(event) {
                    log = log + "target,";
                });

                parent.addEventListener("mousedown", function(event) {
                    log = log + "bubble,";
                });

                target.addEventListener("click", function(event) {
                    event.preventDefault();
                });
                "#,
            )
            .unwrap();

        let target = {
            let document = browser.document();
            let mut pending = vec![document.root()];
            let mut found = None;

            while let Some(id) = pending.pop() {
                let Some(node) = document.get(id) else {
                    continue;
                };

                if node
                    .element()
                    .is_some_and(|element| element.tag_name.eq_ignore_ascii_case("button"))
                {
                    found = Some(id);
                    break;
                }

                pending.extend(node.children().iter().copied());
            }

            found.expect("button target")
        };

        assert!(
            browser
                .dispatch_event(target, "mousedown", true, true)
                .unwrap()
        );

        assert_eq!(
            browser.evaluate("log").unwrap(),
            JsValue::String("capture,target,bubble,".into())
        );

        assert!(
            !browser.dispatch_event(target, "click", true, true).unwrap(),
            "preventDefault must suppress the default action"
        );
    }

    #[test]
    fn mouse_event_constructor_and_legacy_initializer_expose_mouse_interface() {
        let engine = KatzEngine::new();
        let mut browser = engine.new_dom_runtime().unwrap();

        browser
            .evaluate(
                r#"
            let constructedMouseEvent = new MouseEvent("click", {
                bubbles: true,
                cancelable: true,
                clientX: 12.5,
                clientY: 23.75,
                button: 2,
                buttons: 4,
                shiftKey: true,
                altKey: true
            });

            let constructedMouseEventValid =
                window.MouseEvent === MouseEvent &&
                constructedMouseEvent instanceof MouseEvent &&
                constructedMouseEvent instanceof Event &&
                constructedMouseEvent.type === "click" &&
                constructedMouseEvent.bubbles === true &&
                constructedMouseEvent.cancelable === true &&
                constructedMouseEvent.clientX === 12.5 &&
                constructedMouseEvent.clientY === 23.75 &&
                constructedMouseEvent.button === 2 &&
                constructedMouseEvent.buttons === 4 &&
                constructedMouseEvent.shiftKey === true &&
                constructedMouseEvent.altKey === true;

            let legacyMouseEvent = document.createEvent("MouseEvent");
            legacyMouseEvent.initMouseEvent(
                "legacy-click", true, true, window, 0,
                1, 2, 3.5, 4.5,
                true, false, true, false, 1, null
            );

            let legacyMouseEventValid =
                legacyMouseEvent instanceof MouseEvent &&
                legacyMouseEvent instanceof Event &&
                legacyMouseEvent.type === "legacy-click" &&
                legacyMouseEvent.bubbles === true &&
                legacyMouseEvent.cancelable === true &&
                legacyMouseEvent.clientX === 3.5 &&
                legacyMouseEvent.clientY === 4.5 &&
                legacyMouseEvent.button === 1 &&
                legacyMouseEvent.ctrlKey === true &&
                legacyMouseEvent.shiftKey === true;
            "#,
            )
            .unwrap();

        assert_eq!(
            browser.evaluate("constructedMouseEventValid").unwrap(),
            JsValue::Boolean(true)
        );
        assert_eq!(
            browser.evaluate("legacyMouseEventValid").unwrap(),
            JsValue::Boolean(true)
        );
    }

    #[test]
    fn legacy_custom_event_exposes_detail_and_dispatches() {
        let engine = KatzEngine::new();
        let mut browser = engine.new_dom_runtime().unwrap();

        browser
            .evaluate(
                r#"
                var customTarget = document.createElement("div");
                var customDetail = { value: 42 };
                var legacyCustomEvent = document.createEvent("CustomEvent");
                var defaultCustomDetailIsNull = legacyCustomEvent.detail === null;

                legacyCustomEvent.initCustomEvent(
                    "katz-custom-ready",
                    true,
                    true,
                    customDetail
                );

                var customEventReceived = false;
                customTarget.addEventListener("katz-custom-ready", function(event) {
                    customEventReceived =
                        event.detail === customDetail &&
                        event.bubbles === true &&
                        event.cancelable === true &&
                        event.target === customTarget;
                });

                customTarget.dispatchEvent(legacyCustomEvent);

                var legacyCustomEventValid =
                    defaultCustomDetailIsNull &&
                    legacyCustomEvent.detail === customDetail &&
                    customEventReceived;
                "#,
            )
            .unwrap();

        assert_eq!(
            browser.evaluate("legacyCustomEventValid").unwrap(),
            JsValue::Boolean(true)
        );
    }

    #[test]
    fn host_dispatched_mouse_events_expose_properties_and_cancel_defaults() {
        let engine = KatzEngine::new();
        let mut browser = engine.new_dom_runtime().unwrap();

        browser
            .evaluate(
                r#"
                let target = document.createElement("button");
                document.appendChild(target);

                let mousePropertiesValid = false;
                let ordinaryHasNoMouseProperties = false;

                target.addEventListener("mousedown", function(event) {
                    mousePropertiesValid =
                        event.type === "mousedown" &&
                        event.clientX === 123.5 &&
                        event.clientY === 45.25 &&
                        event.button === 2 &&
                        event.buttons === 2 &&
                        event.shiftKey === true &&
                        event.ctrlKey === false &&
                        event.altKey === true &&
                        event.metaKey === false &&
                        event.bubbles === true &&
                        event.cancelable === true;

                    event.preventDefault();
                });

                target.addEventListener("ordinary", function(event) {
                    ordinaryHasNoMouseProperties =
                        event.clientX === undefined &&
                        event.clientY === undefined &&
                        event.button === undefined &&
                        event.buttons === undefined &&
                        event.shiftKey === undefined &&
                        event.ctrlKey === undefined &&
                        event.altKey === undefined &&
                        event.metaKey === undefined;
                });
                "#,
            )
            .unwrap();

        let target = {
            let document = browser.document();
            let mut pending = vec![document.root()];
            let mut found = None;

            while let Some(id) = pending.pop() {
                let Some(node) = document.get(id) else {
                    continue;
                };

                if node
                    .element()
                    .is_some_and(|element| element.tag_name.eq_ignore_ascii_case("button"))
                {
                    found = Some(id);
                    break;
                }

                pending.extend(node.children().iter().copied());
            }

            found.expect("button target")
        };

        let not_cancelled = browser
            .dispatch_mouse_event(
                target,
                "mousedown",
                MouseEventData {
                    client_x: 123.5,
                    client_y: 45.25,
                    button: 2,
                    buttons: 2,
                    shift_key: true,
                    ctrl_key: false,
                    alt_key: true,
                    meta_key: false,
                },
            )
            .unwrap();

        assert!(
            !not_cancelled,
            "preventDefault must cancel the host mouse event"
        );

        assert_eq!(
            browser.evaluate("mousePropertiesValid").unwrap(),
            JsValue::Boolean(true),
            "JavaScript must receive the exact mouse properties"
        );

        assert!(
            browser
                .dispatch_event(target, "ordinary", true, true)
                .unwrap(),
            "ordinary event should remain uncanceled"
        );

        assert_eq!(
            browser.evaluate("ordinaryHasNoMouseProperties").unwrap(),
            JsValue::Boolean(true),
            "ordinary events must not expose mouse-only properties"
        );

        assert!(
            browser
                .dispatch_mouse_event(
                    target,
                    "mousemove",
                    MouseEventData {
                        client_x: 7.0,
                        client_y: 9.0,
                        button: -1,
                        buttons: 0,
                        shift_key: false,
                        ctrl_key: false,
                        alt_key: false,
                        meta_key: false,
                    },
                )
                .unwrap(),
            "uncanceled mousemove should report success"
        );

        assert!(
            browser
                .dispatch_mouse_event(
                    target,
                    "mouseup",
                    MouseEventData {
                        client_x: 7.0,
                        client_y: 9.0,
                        button: 2,
                        buttons: 0,
                        shift_key: false,
                        ctrl_key: false,
                        alt_key: false,
                        meta_key: false,
                    },
                )
                .unwrap(),
            "uncanceled mouseup should report success"
        );
    }

    #[test]
    fn host_dispatched_keyboard_events_expose_properties_and_cancel_defaults() {
        let engine = KatzEngine::new();
        let mut browser = engine.new_dom_runtime().unwrap();

        browser
            .evaluate(
                r#"
                let target = document.createElement("button");
                document.appendChild(target);

                let keyboardSnapshot = "";
                let ordinaryHasNoKeyboardProperties = false;

                target.addEventListener("keydown", function(event) {
                    keyboardSnapshot =
                        event.type + "|" +
                        event.key + "|" +
                        event.code + "|" +
                        event.repeat + "|" +
                        event.shiftKey + "|" +
                        event.ctrlKey + "|" +
                        event.altKey + "|" +
                        event.metaKey + "|" +
                        event.bubbles + "|" +
                        event.cancelable;

                    event.preventDefault();
                });

                target.addEventListener("ordinary", function(event) {
                    ordinaryHasNoKeyboardProperties =
                        event.key === undefined &&
                        event.code === undefined &&
                        event.repeat === undefined &&
                        event.shiftKey === undefined &&
                        event.ctrlKey === undefined &&
                        event.altKey === undefined &&
                        event.metaKey === undefined;
                });
                "#,
            )
            .unwrap();

        let target = {
            let document = browser.document();
            let mut pending = vec![document.root()];
            let mut found = None;

            while let Some(id) = pending.pop() {
                let Some(node) = document.get(id) else {
                    continue;
                };

                if node
                    .element()
                    .is_some_and(|element| element.tag_name.eq_ignore_ascii_case("button"))
                {
                    found = Some(id);
                    break;
                }

                pending.extend(node.children().iter().copied());
            }

            found.expect("button target")
        };

        let not_cancelled = browser
            .dispatch_keyboard_event(
                target,
                "keydown",
                KeyboardEventData {
                    key: " ".into(),
                    code: "Space".into(),
                    repeat: true,
                    shift_key: true,
                    ctrl_key: false,
                    alt_key: true,
                    meta_key: false,
                },
            )
            .unwrap();

        assert!(
            !not_cancelled,
            "preventDefault must cancel the host keyboard event"
        );

        assert_eq!(
            browser.evaluate("keyboardSnapshot").unwrap(),
            JsValue::String("keydown| |Space|true|true|false|true|false|true|true".into()),
            "JavaScript must receive the exact keyboard properties"
        );

        assert!(
            browser
                .dispatch_event(target, "ordinary", true, true)
                .unwrap(),
            "ordinary event should remain uncanceled"
        );

        assert_eq!(
            browser.evaluate("ordinaryHasNoKeyboardProperties").unwrap(),
            JsValue::Boolean(true),
            "ordinary events must not expose keyboard-only properties"
        );

        assert!(
            browser
                .dispatch_keyboard_event(
                    target,
                    "keyup",
                    KeyboardEventData {
                        key: " ".into(),
                        code: "Space".into(),
                        repeat: false,
                        shift_key: false,
                        ctrl_key: false,
                        alt_key: false,
                        meta_key: false,
                    },
                )
                .unwrap(),
            "uncanceled keyup should report success"
        );
    }

    #[test]
    fn element_focus_and_blur_update_active_element_and_dispatch_events() {
        let engine = KatzEngine::new();
        let mut browser = engine.new_dom_runtime().unwrap();

        let result = browser
            .evaluate(
                r#"
                let first = document.createElement("button");
                let second = document.createElement("input");
                document.appendChild(first);
                document.appendChild(second);

                let log = "";

                document.addEventListener("focus", function(event) {
                    log = log + "document-focus;";
                }, true);
                document.addEventListener("blur", function(event) {
                    log = log + "document-blur;";
                }, true);

                first.addEventListener("focus", function(event) {
                    if (event.target === first) {
                        log = log + "first-focus;";
                    }
                });
                first.addEventListener("blur", function(event) {
                    log = log + "first-blur;";
                });
                second.addEventListener("focus", function(event) {
                    log = log + "second-focus;";
                });
                second.addEventListener("blur", function(event) {
                    log = log + "second-blur;";
                });

                first.focus();
                let first_active = document.activeElement === first;
                first.focus();

                second.focus();
                let second_active = document.activeElement === second;

                first.blur();
                second.blur();
                let cleared = document.activeElement === null;

                first_active && second_active && cleared
                    && log === "document-focus;first-focus;document-blur;first-blur;document-focus;second-focus;document-blur;second-blur;";
                "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::Boolean(true));
    }

    #[test]
    fn reentrant_blur_focus_redirects_and_detached_pending_target_stays_unfocused() {
        let engine = KatzEngine::new();
        let mut browser = engine.new_dom_runtime().unwrap();

        let result = browser
            .evaluate(
                r#"
                let first = document.createElement("button");
                let second = document.createElement("button");
                let redirect = document.createElement("button");
                let removed = document.createElement("button");
                document.appendChild(first);
                document.appendChild(second);
                document.appendChild(redirect);
                document.appendChild(removed);

                let log = "";
                first.addEventListener("focus", function() {
                    log = log + "first-focus;";
                });
                first.addEventListener("blur", function() {
                    log = log + "first-blur;";
                    redirect.focus();
                });
                second.addEventListener("focus", function() {
                    log = log + "second-focus;";
                });
                redirect.addEventListener("focus", function() {
                    log = log + "redirect-focus;";
                });

                first.focus();
                second.focus();
                let redirect_won = document.activeElement === redirect
                    && log === "first-focus;first-blur;redirect-focus;";

                redirect.addEventListener("blur", function() {
                    document.removeChild(removed);
                });
                removed.focus();
                let detached_target_stayed_unfocused = document.activeElement === null;

                redirect_won && detached_target_stayed_unfocused;
                "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::Boolean(true));
    }

    #[test]
    fn disconnected_elements_cannot_receive_focus_and_removal_clears_focus() {
        let engine = KatzEngine::new();
        let mut browser = engine.new_dom_runtime().unwrap();

        let result = browser
            .evaluate(
                r#"
                let button = document.createElement("button");
                let calls = 0;

                button.addEventListener("focus", function() {
                    calls = calls + 1;
                });

                button.focus();
                let detached_ignored =
                    document.activeElement === null && calls === 0;

                document.appendChild(button);
                button.focus();
                let connected_focused =
                    document.activeElement === button && calls === 1;

                document.removeChild(button);
                let removal_cleared = document.activeElement === null;

                detached_ignored && connected_focused && removal_cleared;
                "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::Boolean(true));
    }

    #[test]
    fn dom_event_handler_properties_replace_clear_and_cancel_events() {
        let engine = KatzEngine::new();
        let mut browser = engine.new_dom_runtime().unwrap();

        let result = browser
            .evaluate(
                r#"
                let target = document.createElement("button");
                document.appendChild(target);
                let calls = "";

                let initially_null = target.onclick === null;

                target.onclick = function(event) {
                    calls = calls + "old,";
                };
                target.addEventListener("click", function(event) {
                    calls = calls + "listener,";
                });
                target.onclick = function(event) {
                    calls = calls + "handler,";
                    return false;
                };

                let event = document.createEvent("Event");
                event.initEvent("click", true, true);
                let first_result = target.dispatchEvent(event);
                let first_prevented = event.defaultPrevented;

                target.onclick = null;
                let cleared = target.onclick === null;

                event.initEvent("click", true, true);
                let second_result = target.dispatchEvent(event);

                initially_null
                    && first_result === false
                    && first_prevented
                    && cleared
                    && second_result === true
                    && calls === "handler,listener,listener,";
                "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::Boolean(true));
    }

    #[test]
    fn dom_event_handler_properties_preserve_listener_registration_order() {
        let engine = KatzEngine::new();
        let mut browser = engine.new_dom_runtime().unwrap();

        let result = browser
            .evaluate(
                r#"
                let target = document.createElement("div");
                document.appendChild(target);
                let order = "";

                target.addEventListener("ping", function(event) {
                    order = order + "listener,";
                });
                target.onping = function(event) {
                    order = order + "handler,";
                };

                let event = document.createEvent("Event");
                event.initEvent("ping", true, false);
                target.dispatchEvent(event);
                order;
                "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::String("listener,handler,".into()));
    }

    #[test]
    fn dom_event_handler_properties_participate_in_bubbling() {
        let engine = KatzEngine::new();
        let mut browser = engine.new_dom_runtime().unwrap();

        let result = browser
            .evaluate(
                r#"
                let parent = document.createElement("div");
                let child = document.createElement("button");
                parent.appendChild(child);
                document.appendChild(parent);
                let phases = "";

                parent.onping = function(event) {
                    phases = phases + event.eventPhase + ",";
                };
                child.onping = function(event) {
                    phases = phases + event.eventPhase + ",";
                };

                let event = document.createEvent("Event");
                event.initEvent("ping", true, false);
                child.dispatchEvent(event);
                phases;
                "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::String("2,3,".into()));
    }

    #[test]
    fn event_dispatch_runs_capture_target_and_bubble_phases_in_order() {
        let engine = KatzEngine::new();
        let mut browser = engine.new_dom_runtime().unwrap();

        let result = browser
            .evaluate(
                r#"
                let parent = document.createElement("div");
                let child = document.createElement("button");
                parent.appendChild(child);
                document.appendChild(parent);
                let order = "";

                parent.addEventListener("ping", function(event) {
                    order = order + "parent-capture,";
                }, true);
                child.addEventListener("ping", function(event) {
                    order = order + "target-capture,";
                    if (event.target != child || event.currentTarget != child || event.eventPhase != 2) {
                        order = order + "bad-target,";
                    }
                }, { capture: true });
                child.addEventListener("ping", function(event) {
                    order = order + "target-bubble,";
                });
                parent.addEventListener("ping", function(event) {
                    order = order + "parent-bubble,";
                });

                let event = document.createEvent("Event");
                event.initEvent("ping", true, true);
                child.dispatchEvent(event);
                order;
                "#,
            )
            .unwrap();

        assert_eq!(
            result,
            JsValue::String("parent-capture,target-capture,target-bubble,parent-bubble,".into())
        );
    }

    #[test]
    fn event_once_listener_and_cancellation_work() {
        let engine = KatzEngine::new();
        let mut browser = engine.new_dom_runtime().unwrap();

        let result = browser
            .evaluate(
                r#"
                let button = document.createElement("button");
                document.appendChild(button);
                let calls = 0;
                function cancel(event) {
                    calls = calls + 1;
                    event.preventDefault();
                }

                button.addEventListener("submit", cancel, { once: true });
                let event = document.createEvent("Event");
                event.initEvent("submit", false, true);
                let first = button.dispatchEvent(event);
                event.initEvent("submit", false, true);
                let second = button.dispatchEvent(event);

                calls == 1 && first == false && second == true
                    && event.defaultPrevented == false
                    && event.target == button
                    && event.currentTarget == null
                    && event.eventPhase == 0;
                "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::Boolean(true));
    }

    #[test]
    fn event_listener_removal_and_stop_propagation_work() {
        let engine = KatzEngine::new();
        let mut browser = engine.new_dom_runtime().unwrap();

        let result = browser
            .evaluate(
                r#"
                let outer = document.createElement("div");
                let inner = document.createElement("button");
                outer.appendChild(inner);
                document.appendChild(outer);
                let calls = "";

                function removed(event) {
                    calls = calls + "removed,";
                }
                outer.addEventListener("ping", removed);
                outer.removeEventListener("ping", removed);

                outer.addEventListener("ping", function(event) {
                    calls = calls + "outer,";
                });
                inner.addEventListener("ping", function(event) {
                    calls = calls + "inner,";
                    event.stopPropagation();
                });

                let event = document.createEvent("Event");
                event.initEvent("ping", true, false);
                inner.dispatchEvent(event);
                calls;
                "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::String("inner,".into()));
    }

    #[test]
    fn event_stop_immediate_propagation_skips_remaining_target_listeners() {
        let engine = KatzEngine::new();
        let mut browser = engine.new_dom_runtime().unwrap();

        let result = browser
            .evaluate(
                r#"
                let target = document.createElement("button");
                document.appendChild(target);
                let calls = "";
                target.addEventListener("ping", function(event) {
                    calls = calls + "first,";
                    event.stopImmediatePropagation();
                });
                target.addEventListener("ping", function(event) {
                    calls = calls + "second,";
                });

                let event = document.createEvent("Event");
                event.initEvent("ping", true, false);
                target.dispatchEvent(event);
                calls;
                "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::String("first,".into()));
    }

    #[test]
    fn listeners_added_during_dispatch_wait_until_the_next_dispatch() {
        let engine = KatzEngine::new();
        let mut browser = engine.new_dom_runtime().unwrap();

        let result = browser
            .evaluate(
                r#"
                let target = document.createElement("button");
                document.appendChild(target);
                let firstCalls = 0;
                let addedCalls = 0;

                function added(event) {
                    addedCalls = addedCalls + 1;
                }
                function first(event) {
                    firstCalls = firstCalls + 1;
                    target.addEventListener("ping", added);
                }

                target.addEventListener("ping", first);
                let event = document.createEvent("Event");
                event.initEvent("ping", false, false);

                target.dispatchEvent(event);
                let afterFirst = addedCalls;
                target.dispatchEvent(event);

                firstCalls == 2 && afterFirst == 0 && addedCalls == 1;
                "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::Boolean(true));
    }

    #[test]
    fn listeners_removed_during_dispatch_are_skipped_before_their_turn() {
        let engine = KatzEngine::new();
        let mut browser = engine.new_dom_runtime().unwrap();

        let result = browser
            .evaluate(
                r#"
                let target = document.createElement("button");
                document.appendChild(target);
                let calls = "";

                function second(event) {
                    calls = calls + "second,";
                }
                function first(event) {
                    calls = calls + "first,";
                    target.removeEventListener("ping", second);
                }

                target.addEventListener("ping", first);
                target.addEventListener("ping", second);

                let event = document.createEvent("Event");
                event.initEvent("ping", false, false);
                target.dispatchEvent(event);

                calls;
                "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::String("first,".into()));
    }

    #[test]
    fn nested_dispatch_with_a_separate_event_preserves_outer_event_state() {
        let engine = KatzEngine::new();
        let mut browser = engine.new_dom_runtime().unwrap();

        let result = browser
            .evaluate(
                r#"
                let target = document.createElement("button");
                document.appendChild(target);
                let calls = "";
                let innerEvent = document.createEvent("Event");
                innerEvent.initEvent("inner", false, false);

                function listener(event) {
                    if (event.type == "outer") {
                        calls = calls + "outer-start,";
                        target.dispatchEvent(innerEvent);
                        calls = calls + "outer-end,";
                    } else {
                        calls = calls + "inner,";
                    }
                }

                target.addEventListener("outer", listener);
                target.addEventListener("inner", listener);

                let outerEvent = document.createEvent("Event");
                outerEvent.initEvent("outer", false, false);
                target.dispatchEvent(outerEvent);

                calls == "outer-start,inner,outer-end,"
                    && outerEvent.currentTarget == null
                    && outerEvent.eventPhase == 0
                    && innerEvent.currentTarget == null
                    && innerEvent.eventPhase == 0;
                "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::Boolean(true));
    }

    #[test]
    fn listener_errors_reset_dispatch_state_and_once_listener_is_removed() {
        let engine = KatzEngine::new();
        let mut browser = engine.new_dom_runtime().unwrap();

        browser
            .js_runtime_mut()
            .register_native_function("explode", |_arguments| {
                Err(JsError::Type("intentional listener failure".into()))
            })
            .unwrap();

        let first = browser.evaluate(
            r#"
            let target = document.createElement("button");
            document.appendChild(target);
            let event = document.createEvent("Event");
            event.initEvent("failure", false, false);
            target.addEventListener("failure", explode, { once: true });
            target.dispatchEvent(event);
            "#,
        );

        assert!(matches!(first, Err(JsError::Type(_))));

        let recovered = browser
            .evaluate(
                r#"
                event.currentTarget == null
                    && event.eventPhase == 0
                    && target.dispatchEvent(event) == true;
                "#,
            )
            .unwrap();

        assert_eq!(recovered, JsValue::Boolean(true));
    }

    #[test]
    fn inline_script_executes_against_the_shared_document() {
        let engine = KatzEngine::new();
        let mut browser = engine
            .parse_html_runtime(
                "<html><body><p id='output'>before</p><script>document.getElementById('output').textContent = 'executed';</script></body></html>",
            )
            .unwrap();

        let report = browser.execute_inline_scripts().unwrap();

        assert_eq!(report.discovered, 1);
        assert_eq!(report.executed, 1);
        assert_eq!(report.skipped, 0);
        assert!(report.errors.is_empty());

        assert_eq!(
            browser
                .evaluate("document.getElementById('output').textContent")
                .unwrap(),
            JsValue::String("executed".into())
        );
    }

    #[test]
    fn detached_dynamic_script_waits_for_connection_and_runs_only_once() {
        let engine = KatzEngine::new();
        let mut browser = engine
            .parse_html_runtime(
                "<html><body><div id='host'></div><p id='output'>before</p></body></html>",
            )
            .unwrap();

        // Consume the parser report before testing dynamic execution.
        let parser_report = browser.execute_inline_scripts().unwrap();
        assert_eq!(parser_report.discovered, 0);

        let result = browser
            .evaluate(
                r#"
                let host = document.getElementById("host");
                let output = document.getElementById("output");
                let script = document.createElement("script");

                script.textContent = "document.getElementById('output').textContent = document.getElementById('output').textContent + 'x';";

                let detached = output.textContent == "before";

                host.appendChild(script);
                let afterFirstInsert = output.textContent;

                host.removeChild(script);
                host.appendChild(script);

                detached
                    && afterFirstInsert == "beforex"
                    && output.textContent == "beforex";
                "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::Boolean(true));

        let report = browser.take_dynamic_script_report();
        assert_eq!(report.discovered, 1);
        assert_eq!(report.executed, 1);
        assert_eq!(report.skipped, 0);
        assert!(report.errors.is_empty());

        // The later document-wide scan must not retry the dynamic script.
        let later_report = browser.execute_inline_scripts().unwrap();
        assert_eq!(later_report.discovered, 1);
        assert_eq!(later_report.skipped, 1);
        assert_eq!(later_report.executed, 0);
    }

    #[test]
    fn insert_before_executes_a_newly_connected_script() {
        let engine = KatzEngine::new();
        let mut browser = engine
            .parse_html_runtime(
                "<html><body><div id='host'><span id='anchor'></span></div><p id='output'>before</p></body></html>",
            )
            .unwrap();

        let result = browser
            .evaluate(
                r#"
                let host = document.getElementById("host");
                let anchor = document.getElementById("anchor");
                let output = document.getElementById("output");
                let script = document.createElement("script");

                script.textContent = "document.getElementById('output').textContent = document.getElementById('output').textContent + 'I';";
                host.insertBefore(script, anchor);

                output.textContent == "beforeI"
                    && script.parentNode == host
                    && script.nextSibling == anchor;
                "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::Boolean(true));

        let report = browser.take_dynamic_script_report();
        assert_eq!(report.discovered, 1);
        assert_eq!(report.executed, 1);
        assert_eq!(report.skipped, 0);
        assert!(report.errors.is_empty());
    }

    #[test]
    fn replace_child_executes_a_newly_connected_script() {
        let engine = KatzEngine::new();
        let mut browser = engine
            .parse_html_runtime(
                "<html><body><div id='host'><span id='old'></span></div><p id='output'>before</p></body></html>",
            )
            .unwrap();

        let result = browser
            .evaluate(
                r#"
                let host = document.getElementById("host");
                let oldChild = document.getElementById("old");
                let script = document.createElement("script");

                script.textContent = "document.getElementById('output').textContent = document.getElementById('output').textContent + 'R';";
                host.replaceChild(script, oldChild);

                document.getElementById("output").textContent == "beforeR"
                    && oldChild.parentNode == null
                    && script.parentNode == host;
                "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::Boolean(true));

        let report = browser.take_dynamic_script_report();
        assert_eq!(report.discovered, 1);
        assert_eq!(report.executed, 1);
        assert_eq!(report.skipped, 0);
        assert!(report.errors.is_empty());
    }

    #[test]
    fn nested_dynamic_script_insertion_runs_in_insertion_order() {
        let engine = KatzEngine::new();
        let mut browser = engine
            .parse_html_runtime(
                "<html><body><div id='host'></div><p id='output'></p></body></html>",
            )
            .unwrap();

        let result = browser
            .evaluate(
                r#"
                let outer = document.createElement("script");
                outer.textContent =
                    "let inner = document.createElement('script'); \
                     inner.textContent = \"document.getElementById('output').textContent = document.getElementById('output').textContent + 'child';\"; \
                     document.getElementById('host').appendChild(inner); \
                     document.getElementById('output').textContent = document.getElementById('output').textContent + 'parent';";

                document.getElementById("host").appendChild(outer);

                document.getElementById("output").textContent == "childparent";
                "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::Boolean(true));

        let report = browser.take_dynamic_script_report();
        assert_eq!(report.discovered, 2);
        assert_eq!(report.executed, 2);
        assert_eq!(report.skipped, 0);
        assert!(report.errors.is_empty());
    }

    #[test]
    fn dynamic_script_does_not_capture_callers_local_scope() {
        let engine = KatzEngine::new();
        let mut browser = engine
            .parse_html_runtime(
                "<html><body><div id='host'></div><p id='output'>unchanged</p></body></html>",
            )
            .unwrap();

        let result = browser
            .evaluate(
                r#"
                function insertFromCaller() {
                    let privateValue = "caller-local";
                    let script = document.createElement("script");

                    script.textContent =
                        "document.getElementById('output').textContent = privateValue;";

                    document.getElementById("host").appendChild(script);
                    return "caller-restored";
                }

                insertFromCaller();
                "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::String("caller-restored".into()));
        assert_eq!(
            browser
                .evaluate("document.getElementById('output').textContent")
                .unwrap(),
            JsValue::String("unchanged".into())
        );

        let report = browser.take_dynamic_script_report();
        assert_eq!(report.discovered, 1);
        assert_eq!(report.executed, 0);
        assert_eq!(report.skipped, 0);
        assert_eq!(report.errors.len(), 1);
        assert!(matches!(&report.errors[0].error, JsError::Reference(_)));
    }

    #[test]
    fn scripts_inside_inserted_document_fragments_execute_when_connected() {
        let engine = KatzEngine::new();
        let mut browser = engine
            .parse_html_runtime(
                "<html><body><div id='host'></div><p id='output'>before</p></body></html>",
            )
            .unwrap();

        let result = browser
            .evaluate(
                r#"
                let host = document.getElementById("host");
                let output = document.getElementById("output");
                let fragment = document.createDocumentFragment();
                let script = document.createElement("script");

                script.textContent =
                    "document.getElementById('output').textContent = 'fragment-ran';";

                fragment.appendChild(script);
                let detached = output.textContent == "before";

                host.appendChild(fragment);

                detached
                    && output.textContent == "fragment-ran"
                    && script.parentNode == host;
                "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::Boolean(true));

        let report = browser.take_dynamic_script_report();
        assert_eq!(report.discovered, 1);
        assert_eq!(report.executed, 1);
        assert_eq!(report.skipped, 0);
        assert!(report.errors.is_empty());
    }

    #[test]
    fn disabled_scripting_skips_dynamically_inserted_scripts() {
        let engine = KatzEngine::new();
        let mut browser = engine
            .parse_html_runtime_with_scripting(
                "<html><body><div id='host'></div><p id='output'>before</p></body></html>",
                false,
            )
            .unwrap();

        let result = browser
            .evaluate(
                r#"
                let script = document.createElement("script");
                script.textContent =
                    "document.getElementById('output').textContent = 'executed';";

                document.getElementById("host").appendChild(script);
                document.getElementById("output").textContent;
                "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::String("before".into()));

        let report = browser.take_dynamic_script_report();
        assert_eq!(report.discovered, 1);
        assert_eq!(report.executed, 0);
        assert_eq!(report.skipped, 1);
        assert!(report.errors.is_empty());
    }

    #[test]
    fn dynamic_script_errors_do_not_block_later_insertions() {
        let engine = KatzEngine::new();
        let mut browser = engine
            .parse_html_runtime(
                "<html><body><div id='host'></div><p id='output'>before</p></body></html>",
            )
            .unwrap();

        let result = browser
            .evaluate(
                r#"
                let host = document.getElementById("host");

                let broken = document.createElement("script");
                broken.textContent = "missingDynamicFunction();";
                host.appendChild(broken);

                let working = document.createElement("script");
                working.textContent =
                    "document.getElementById('output').textContent = 'later-script-ran';";
                host.appendChild(working);

                document.getElementById("output").textContent;
                "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::String("later-script-ran".into()));

        let report = browser.take_dynamic_script_report();
        assert_eq!(report.discovered, 2);
        assert_eq!(report.executed, 1);
        assert_eq!(report.skipped, 0);
        assert_eq!(report.errors.len(), 1);
        assert!(matches!(&report.errors[0].error, JsError::Reference(_)));
    }

    #[test]
    fn inline_scripts_execute_in_document_order_in_one_runtime() {
        let engine = KatzEngine::new();
        let mut browser = engine
            .parse_html_runtime(
                r#"
                <html><body>
                    <p id="output"></p>
                    <script>let sequence = "first";</script>
                    <script>
                        sequence = sequence + "-second";
                        document.getElementById("output").textContent = sequence;
                    </script>
                </body></html>
                "#,
            )
            .unwrap();

        let report = browser.execute_inline_scripts().unwrap();

        assert_eq!(report.discovered, 2);
        assert_eq!(report.executed, 2);
        assert!(report.errors.is_empty());
        assert_eq!(
            browser.evaluate("sequence").unwrap(),
            JsValue::String("first-second".into())
        );
        assert_eq!(
            browser
                .evaluate("document.getElementById('output').textContent")
                .unwrap(),
            JsValue::String("first-second".into())
        );
    }

    #[test]
    fn external_classic_without_loader_errors_while_inline_modules_execute() {
        let engine = KatzEngine::new();
        let mut browser = engine
            .parse_html_runtime(
                r#"
                <html><body>
                    <p id="output"></p>
                    <script src="/external.js">externalRan = true;</script>
                    <script type="module">let moduleValue = "module-private";</script>
                    <script type="application/json">{"key":"value"}</script>
                    <script>document.getElementById("output").textContent = "classic";</script>
                </body></html>
                "#,
            )
            .unwrap();

        let report = browser.execute_inline_scripts().unwrap();

        assert_eq!(report.discovered, 4);
        assert_eq!(report.executed, 2);
        assert_eq!(report.skipped, 1);
        assert_eq!(report.errors.len(), 1);
        assert!(matches!(
            browser.evaluate("moduleValue"),
            Err(JsError::Reference(_))
        ));
        assert_eq!(
            browser
                .evaluate("document.getElementById('output').textContent")
                .unwrap(),
            JsValue::String("classic".into())
        );
    }

    #[test]
    fn parser_inline_module_executes_after_parsing_in_isolated_scope() {
        let engine = KatzEngine::new();
        let mut browser = engine
            .parse_html_runtime(
                r#"
                <html><body>
                    <p id="output">before</p>
                    <script type="module">
                        let moduleValue = document.getElementById("later").textContent;
                        document.getElementById("output").textContent = moduleValue;
                    </script>
                    <p id="later">parsed</p>
                </body></html>
                "#,
            )
            .unwrap();

        let report = browser.execute_inline_scripts().unwrap();
        assert_eq!(report.discovered, 1);
        assert_eq!(report.executed, 1);
        assert_eq!(report.skipped, 0);
        assert!(report.errors.is_empty());
        assert!(matches!(
            browser.evaluate("moduleValue"),
            Err(JsError::Reference(_))
        ));
        assert_eq!(
            browser
                .evaluate("document.getElementById('output').textContent")
                .unwrap(),
            JsValue::String("parsed".into())
        );
    }

    #[test]
    fn parser_deferred_classic_and_module_scripts_preserve_document_order() {
        let engine = KatzEngine::new();
        let (loader, requests) = fake_resource_loader([
            (
                "/classic-defer.js".to_owned(),
                fake_script_response(
                    r#"document.getElementById("output").textContent = document.getElementById("output").textContent + "-classic";"#,
                    "text/javascript",
                ),
            ),
            (
                "/external-module.js".to_owned(),
                fake_script_response(
                    r#"document.getElementById("output").textContent = document.getElementById("output").textContent + "-external-module";"#,
                    "text/javascript",
                ),
            ),
        ]);

        let mut browser = engine
            .parse_html_runtime_with_resource_loader(
                r#"
                <html><body>
                    <p id="output">start</p>
                    <script type="module">
                        document.getElementById("output").textContent =
                            document.getElementById("output").textContent + "-inline-module";
                    </script>
                    <script defer src="/classic-defer.js"></script>
                    <script type="module" src="/external-module.js"></script>
                </body></html>
                "#,
                Some("https://example.test/index.html".to_owned()),
                loader,
            )
            .unwrap();

        let report = browser.execute_inline_scripts().unwrap();

        assert_eq!(report.discovered, 3);
        assert_eq!(report.executed, 3);
        assert_eq!(report.skipped, 0);
        assert!(report.errors.is_empty());

        assert_eq!(
            browser
                .evaluate("document.getElementById('output').textContent")
                .unwrap(),
            JsValue::String("start-inline-module-classic-external-module".into())
        );

        let requests = requests.borrow();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].src, "/classic-defer.js");
        assert_eq!(requests[1].src, "/external-module.js");
    }

    #[test]
    fn parser_deferred_module_cannot_use_document_write() {
        let engine = KatzEngine::new();
        let mut browser = engine
            .parse_html_runtime(
                r#"
                <html><body>
                    <p id="output">unchanged</p>
                    <script type="module">
                        document.write('<p id="injected">unexpected</p>');
                    </script>
                </body></html>
                "#,
            )
            .unwrap();

        let report = browser.execute_inline_scripts().unwrap();

        assert_eq!(report.discovered, 1);
        assert_eq!(report.executed, 0);
        assert_eq!(report.errors.len(), 1);

        assert_eq!(
            browser
                .evaluate("document.getElementById('injected') === null")
                .unwrap(),
            JsValue::Boolean(true)
        );
        assert_eq!(
            browser
                .evaluate("document.getElementById('output').textContent")
                .unwrap(),
            JsValue::String("unchanged".into())
        );
    }

    #[test]
    fn import_map_recovers_invalid_entries_as_blocked_mappings() {
        let map = super::parse_import_map(
            r#"{
                "imports": {
                    "good": "./good.js",
                    "bad-target": "vendor.js",
                    "bad-prefix/": "./not-a-directory",
                    "": "/empty-key.js"
                }
            }"#,
            "https://example.test/app/index.html",
        )
        .unwrap();

        assert_eq!(
            super::resolve_module_specifier("https://example.test/app/main.js", "good", &map,)
                .unwrap(),
            "https://example.test/app/good.js"
        );

        assert!(super::resolve_module_specifier(
            "https://example.test/app/main.js",
            "bad-target",
            &map,
        )
        .is_err());

        assert!(
            super::resolve_module_specifier(
                "https://example.test/app/main.js",
                "bad-prefix/file.js",
                &map,
            )
            .is_err()
        );

        assert!(!map.imports.contains_key(""));
    }

    #[test]
    fn import_map_prefix_cannot_escape_its_target_directory() {
        let map = super::parse_import_map(
            r#"{"imports":{"pkg/":"./packages/"}}"#,
            "https://example.test/app/index.html",
        )
        .unwrap();

        assert_eq!(
            super::resolve_module_specifier(
                "https://example.test/app/main.js",
                "pkg/utils.js",
                &map,
            )
            .unwrap(),
            "https://example.test/app/packages/utils.js"
        );

        assert!(
            super::resolve_module_specifier(
                "https://example.test/app/main.js",
                "pkg/../private.js",
                &map,
            )
            .is_err()
        );
    }

    #[test]
    fn import_map_merge_filters_only_rules_affecting_resolved_modules() {
        let mut existing = super::ImportMap::default();
        existing.imports.insert(
            "lodash".to_owned(),
            Some("https://example.test/old-lodash.js".to_owned()),
        );

        let later = super::parse_import_map(
            r#"{
                "imports": {
                    "pkg": "/new-pkg.js",
                    "pkg/": "/new-pkg/",
                    "pkg-extra": "/pkg-extra.js",
                    "https://example.test/already/": "/would-change/",
                    "https://example.test/already/file.js/child": "/would-change-child.js",
                    "lodash": "/new-lodash.js",
                    "unrelated": "/unrelated.js"
                },
                "scopes": {
                    "/app/": {
                        "pkg": "/scoped-pkg.js",
                        "other": "/scoped-other.js"
                    },
                    "/vendor/": {
                        "pkg": "/vendor-pkg.js"
                    }
                }
            }"#,
            "https://example.test/index.html",
        )
        .unwrap();

        let mut resolved = std::collections::HashSet::new();
        resolved.insert(super::SpecifierResolutionRecord {
            serialized_base_url: "https://example.test/app/main.js".to_owned(),
            specifier: "pkg".to_owned(),
            specifier_as_url: None,
        });
        resolved.insert(super::SpecifierResolutionRecord {
            serialized_base_url: "https://example.test/app/main.js".to_owned(),
            specifier: "https://example.test/already/file.js".to_owned(),
            specifier_as_url: Some("https://example.test/already/file.js".to_owned()),
        });

        existing.merge(later, &resolved);

        assert!(!existing.imports.contains_key("pkg"));
        assert!(!existing.imports.contains_key("pkg/"));
        assert!(!existing.imports.contains_key("pkg-extra"));
        assert!(
            existing
                .imports
                .contains_key("https://example.test/already/")
        );
        assert!(
            !existing
                .imports
                .contains_key("https://example.test/already/file.js/child")
        );
        assert_eq!(
            existing.imports.get("lodash"),
            Some(&Some("https://example.test/old-lodash.js".to_owned()))
        );
        assert!(existing.imports.contains_key("unrelated"));

        let app_scope = existing.scopes.get("https://example.test/app/").unwrap();
        assert!(!app_scope.contains_key("pkg"));
        assert!(app_scope.contains_key("other"));

        let vendor_scope = existing.scopes.get("https://example.test/vendor/").unwrap();
        assert!(vendor_scope.contains_key("pkg"));
    }

    #[test]
    fn import_map_resolves_exact_and_prefix_mappings() {
        let map = super::parse_import_map(
            r#"{"imports":{"react":"./vendor/react.js","pkg/":"./packages/"}}"#,
            "https://example.test/app/index.html",
        )
        .unwrap();

        assert_eq!(
            super::resolve_module_specifier("https://example.test/app/main.js", "react", &map,)
                .unwrap(),
            "https://example.test/app/vendor/react.js"
        );
        assert_eq!(
            super::resolve_module_specifier(
                "https://example.test/app/main.js",
                "pkg/utils.js",
                &map,
            )
            .unwrap(),
            "https://example.test/app/packages/utils.js"
        );
    }

    #[test]
    fn import_map_uses_longest_matching_scope_before_global_imports() {
        let map = super::parse_import_map(
            r#"{
                "imports":{"tool":"/global/tool.js","fallback":"/global/fallback.js"},
                "scopes":{
                    "/app/":{"tool":"/scoped/tool.js"},
                    "/app/deep/":{"tool":"/deep/tool.js"}
                }
            }"#,
            "https://example.test/index.html",
        )
        .unwrap();

        assert_eq!(
            super::resolve_module_specifier("https://example.test/app/deep/main.js", "tool", &map,)
                .unwrap(),
            "https://example.test/deep/tool.js"
        );
        assert_eq!(
            super::resolve_module_specifier("https://example.test/app/main.js", "tool", &map,)
                .unwrap(),
            "https://example.test/scoped/tool.js"
        );
        assert_eq!(
            super::resolve_module_specifier("https://example.test/app/main.js", "fallback", &map,)
                .unwrap(),
            "https://example.test/global/fallback.js"
        );
    }

    #[test]
    fn import_map_null_entries_and_invalid_prefixes_block_resolution() {
        let map = super::parse_import_map(
            r#"{"imports":{"blocked":null}}"#,
            "https://example.test/index.html",
        )
        .unwrap();

        assert!(
            super::resolve_module_specifier("https://example.test/main.js", "blocked", &map,)
                .is_err()
        );

        let invalid_prefix_map = super::parse_import_map(
            r#"{"imports":{"pkg/":"https://cdn.example.test/pkg"}}"#,
            "https://example.test/index.html",
        )
        .unwrap();

        assert!(
            super::resolve_module_specifier(
                "https://example.test/main.js",
                "pkg/file.js",
                &invalid_prefix_map,
            )
            .is_err()
        );

        assert!(super::parse_import_map("{not-json", "https://example.test/index.html",).is_err());
    }

    #[test]
    fn parser_import_map_and_external_module_use_first_base_href() {
        let engine = KatzEngine::new();
        let (loader, requests) = fake_resource_loader([
            (
                "./modules/main.js".to_owned(),
                fake_script_response(
                    r#"import { message } from "pkg"; document.getElementById("output").textContent = message;"#,
                    "text/javascript",
                ),
            ),
            (
                "https://example.test/assets/vendor/pkg.js".to_owned(),
                fake_script_response(
                    r#"export const message = "base-href-loaded";"#,
                    "text/javascript",
                ),
            ),
        ]);

        let mut browser = engine
            .parse_html_runtime_with_resource_loader(
                r#"
                <html><head>
                    <base href="/assets/">
                    <base href="/ignored/">
                </head><body>
                    <p id="output"></p>
                    <script type="importmap">
                        {"imports":{"pkg":"./vendor/pkg.js"}}
                    </script>
                    <script type="module" src="./modules/main.js"></script>
                </body></html>
                "#,
                Some("https://example.test/index.html".to_owned()),
                loader,
            )
            .unwrap();

        let report = browser.execute_inline_scripts().unwrap();
        assert_eq!(report.discovered, 2);
        assert_eq!(report.executed, 1);
        assert_eq!(report.skipped, 1);
        assert!(report.errors.is_empty());

        assert_eq!(
            browser
                .evaluate("document.getElementById('output').textContent")
                .unwrap(),
            JsValue::String("base-href-loaded".into())
        );

        let requests = requests.borrow();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[0].base_url.as_deref(),
            Some("https://example.test/assets/")
        );
        assert_eq!(requests[1].src, "https://example.test/assets/vendor/pkg.js");
    }

    #[test]
    fn parser_external_module_rejects_invalid_first_base_href() {
        for href in ["http://[", "data:text/html,unsafe", "javascript:alert(1)"] {
            let engine = KatzEngine::new();
            let (loader, requests) = fake_resource_loader([(
                "./main.js".to_owned(),
                fake_script_response("export const loaded = true;", "text/javascript"),
            )]);

            let html = format!(
                r#"
                <html><head>
                    <base href="{href}">
                    <base href="/ignored/">
                </head><body>
                    <script type="module" src="./main.js"></script>
                </body></html>
                "#
            );

            let mut browser = engine
                .parse_html_runtime_with_resource_loader(
                    &html,
                    Some("https://example.test/index.html".to_owned()),
                    loader,
                )
                .unwrap();

            let report = browser.execute_inline_scripts().unwrap();

            assert_eq!(report.discovered, 1, "href={href}");
            assert_eq!(report.executed, 1, "href={href}");
            assert!(report.errors.is_empty(), "href={href}: {:?}", report.errors);

            let requests = requests.borrow();
            assert_eq!(requests.len(), 1, "href={href}");
            assert_eq!(
                requests[0].base_url.as_deref(),
                Some("https://example.test/index.html"),
                "href={href}"
            );
        }
    }

    #[test]
    fn parser_import_map_resolves_bare_module_dependencies() {
        let engine = KatzEngine::new();
        let (loader, requests) = fake_resource_loader([
            (
                "/modules/main.js".to_owned(),
                fake_script_response(
                    r#"import { message } from "pkg"; document.getElementById("output").textContent = message;"#,
                    "text/javascript",
                ),
            ),
            (
                "https://example.test/vendor/pkg.js".to_owned(),
                fake_script_response(
                    r#"export const message = "import-map-loaded";"#,
                    "text/javascript",
                ),
            ),
        ]);

        let mut browser = engine
            .parse_html_runtime_with_resource_loader(
                r#"
                <html><body>
                    <p id="output"></p>
                    <script type="importmap">
                        {"imports":{"pkg":"/vendor/pkg.js"}}
                    </script>
                    <script type="module" src="/modules/main.js"></script>
                </body></html>
                "#,
                Some("https://example.test/index.html".to_owned()),
                loader,
            )
            .unwrap();

        let report = browser.execute_inline_scripts().unwrap();
        assert_eq!(report.discovered, 2);
        assert_eq!(report.executed, 1);
        assert_eq!(report.skipped, 1);
        assert!(report.errors.is_empty());
        assert_eq!(
            browser
                .evaluate("document.getElementById('output').textContent")
                .unwrap(),
            JsValue::String("import-map-loaded".into())
        );

        let requests = requests.borrow();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].src, "https://example.test/vendor/pkg.js");
    }

    #[test]
    fn import_map_integrity_normalizes_urls_and_preserves_earlier_entries() {
        let mut earlier = super::parse_import_map(
            r#"{
                "integrity": {
                    "/vendor/pkg.js": "sha256-earlier",
                    "./relative.js": "sha384-relative",
                    "bare-package": "sha256-bare",
                    "/not-a-string.js": 42
                }
            }"#,
            "https://example.test/app/index.html",
        )
        .unwrap();

        let later = super::parse_import_map(
            r#"{
                "integrity": {
                    "/vendor/pkg.js": "sha512-later",
                    "/vendor/other.js": "sha256-new"
                }
            }"#,
            "https://example.test/app/index.html",
        )
        .unwrap();

        earlier.merge(later, &std::collections::HashSet::new());

        assert_eq!(
            earlier.integrity.get("https://example.test/vendor/pkg.js"),
            Some(&"sha256-earlier".to_owned())
        );
        assert_eq!(
            earlier
                .integrity
                .get("https://example.test/app/relative.js"),
            Some(&"sha384-relative".to_owned())
        );
        assert_eq!(
            earlier
                .integrity
                .get("https://example.test/vendor/other.js"),
            Some(&"sha256-new".to_owned())
        );

        assert!(!earlier.integrity.contains_key("bare-package"));
        assert!(
            !earlier
                .integrity
                .contains_key("https://example.test/not-a-string.js")
        );
    }

    #[test]
    fn sri_verification_supports_sha2_and_strongest_algorithm_priority() {
        let bytes = b"Katz Browser integrity test";
        let sha256 = test_sri_token("sha256", bytes);
        let sha384 = test_sri_token("sha384", bytes);
        let sha512 = test_sri_token("sha512", bytes);

        assert!(super::verify_integrity_metadata(bytes, &sha256));
        assert!(super::verify_integrity_metadata(bytes, &sha384));
        assert!(super::verify_integrity_metadata(bytes, &sha512));

        // SHA-512 takes precedence over a matching SHA-256 digest.
        assert!(!super::verify_integrity_metadata(
            bytes,
            &format!("{sha256} sha512-wrong")
        ));

        // A correct SHA-512 digest succeeds even when the weaker digest differs.
        assert!(super::verify_integrity_metadata(
            bytes,
            &format!("sha256-wrong {sha512}")
        ));

        // Multiple hashes at the strongest level are alternatives.
        assert!(super::verify_integrity_metadata(
            bytes,
            &format!("sha512-wrong {sha512}")
        ));

        // Algorithm tokens are ASCII case-insensitive, and options are ignored.
        let uppercase = sha512.replacen("sha512-", "SHA512-", 1) + "?test-option";
        assert!(super::verify_integrity_metadata(bytes, &uppercase));

        // The SRI parser uses the field after the first hyphen as the digest.
        let extra_field = format!("{sha512}-ignored-extra-field");
        assert!(super::verify_integrity_metadata(bytes, &extra_field));

        // ASCII whitespace separates metadata tokens, including tabs.
        // SHA-512 remains strongest when tokens are tab-separated.
        let tab_separated = format!("{sha256}\t{sha512}");
        assert!(super::verify_integrity_metadata(bytes, &tab_separated));

        // Unknown algorithms produce no supported integrity requirement.
        assert!(super::verify_integrity_metadata(bytes, "md5-deadbeef"));
        assert!(super::verify_integrity_metadata(bytes, ""));
    }

    #[test]
    fn parser_module_dependency_passes_matching_import_map_integrity() {
        let engine = KatzEngine::new();
        let dependency_body = r#"export const message = "integrity-ok";"#;
        let metadata = test_sri_token("sha256", dependency_body.as_bytes());

        let main_body = r#"
            import { message } from "pkg";
            document.getElementById("output").textContent = message;
        "#;

        let (loader, requests) = fake_resource_loader([
            (
                "/modules/main.js".to_owned(),
                fake_script_response(main_body, "text/javascript"),
            ),
            (
                "https://example.test/vendor/pkg.js".to_owned(),
                fake_script_response(dependency_body, "text/javascript"),
            ),
        ]);

        let html = format!(
            r#"
            <html><body>
                <p id="output">before</p>
                <script type="importmap">
                    {{
                        "imports": {{"pkg": "/vendor/pkg.js"}},
                        "integrity": {{"/vendor/pkg.js": "{metadata}"}}
                    }}
                </script>
                <script type="module" src="/modules/main.js"></script>
            </body></html>
            "#
        );

        let mut browser = engine
            .parse_html_runtime_with_resource_loader(
                &html,
                Some("https://example.test/index.html".to_owned()),
                loader,
            )
            .unwrap();

        let report = browser.execute_inline_scripts().unwrap();

        assert_eq!(report.discovered, 2);
        assert_eq!(report.executed, 1);
        assert_eq!(report.skipped, 1);
        assert!(report.errors.is_empty());

        assert_eq!(
            browser
                .evaluate("document.getElementById('output').textContent")
                .unwrap(),
            JsValue::String("integrity-ok".into())
        );

        let requests = requests.borrow();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].src, "https://example.test/vendor/pkg.js");
    }

    #[test]
    fn parser_module_dependency_rejects_integrity_mismatch() {
        let engine = KatzEngine::new();
        let expected_body = r#"export const message = "expected";"#;
        let tampered_body = r#"export const message = "tampered";"#;
        let metadata = test_sri_token("sha256", expected_body.as_bytes());

        let main_body = r#"
            import { message } from "pkg";
            document.getElementById("output").textContent = message;
        "#;

        let (loader, requests) = fake_resource_loader([
            (
                "/modules/main.js".to_owned(),
                fake_script_response(main_body, "text/javascript"),
            ),
            (
                "https://example.test/vendor/pkg.js".to_owned(),
                fake_script_response(tampered_body, "text/javascript"),
            ),
        ]);

        let html = format!(
            r#"
            <html><body>
                <p id="output">before</p>
                <script type="importmap">
                    {{
                        "imports": {{"pkg": "/vendor/pkg.js"}},
                        "integrity": {{"/vendor/pkg.js": "{metadata}"}}
                    }}
                </script>
                <script type="module" src="/modules/main.js"></script>
            </body></html>
            "#
        );

        let mut browser = engine
            .parse_html_runtime_with_resource_loader(
                &html,
                Some("https://example.test/index.html".to_owned()),
                loader,
            )
            .unwrap();

        let report = browser.execute_inline_scripts().unwrap();

        assert_eq!(report.discovered, 2);
        assert_eq!(report.errors.len(), 1);
        assert!(
            format!("{:?}", report.errors[0].error).contains("Subresource integrity check failed"),
            "unexpected error: {:?}",
            report.errors[0].error
        );

        // The entry module must not execute after its dependency fails SRI.
        assert_eq!(
            browser
                .evaluate("document.getElementById('output').textContent")
                .unwrap(),
            JsValue::String("before".into())
        );

        assert_eq!(requests.borrow().len(), 2);
    }

    #[test]
    fn parser_late_import_map_adds_mapping_for_deferred_module() {
        let engine = KatzEngine::new();
        let (loader, requests) = fake_resource_loader([
            (
                "/modules/main.js".to_owned(),
                fake_script_response(
                    r#"import { message } from "late-pkg"; document.getElementById("output").textContent = message;"#,
                    "text/javascript",
                ),
            ),
            (
                "https://example.test/vendor/late.js".to_owned(),
                fake_script_response(
                    r#"export const message = "late-map-loaded";"#,
                    "text/javascript",
                ),
            ),
        ]);

        let mut browser = engine
            .parse_html_runtime_with_resource_loader(
                r#"
                <html><body>
                    <p id="output"></p>
                    <script type="module" src="/modules/main.js"></script>
                    <script type="importmap">
                        {"imports":{"late-pkg":"/vendor/late.js"}}
                    </script>
                </body></html>
                "#,
                Some("https://example.test/index.html".to_owned()),
                loader,
            )
            .unwrap();

        let report = browser.execute_inline_scripts().unwrap();
        assert_eq!(report.discovered, 2);
        assert_eq!(report.executed, 1);
        assert_eq!(report.skipped, 1);
        assert!(report.errors.is_empty());

        assert_eq!(
            browser
                .evaluate("document.getElementById('output').textContent")
                .unwrap(),
            JsValue::String("late-map-loaded".into())
        );

        assert_eq!(
            requests.borrow()[1].src,
            "https://example.test/vendor/late.js"
        );
    }

    #[test]
    fn external_module_loads_relative_dependency_from_entry_url() {
        let engine = KatzEngine::new();
        let (loader, requests) = fake_resource_loader([
            (
                "/modules/main.js".to_owned(),
                fake_script_response(
                    r#"import { message } from "./dep.js"; document.getElementById("output").textContent = message;"#,
                    "text/javascript",
                ),
            ),
            (
                "https://example.test/modules/dep.js".to_owned(),
                fake_script_response(
                    r#"export const message = "relative-dependency";"#,
                    "text/javascript",
                ),
            ),
        ]);

        let mut browser = engine
            .parse_html_runtime_with_resource_loader(
                r#"<html><body>
                    <p id="output"></p>
                    <script type="module" src="/modules/main.js"></script>
                </body></html>"#,
                Some("https://example.test/index.html".to_owned()),
                loader,
            )
            .unwrap();

        let report = browser.execute_inline_scripts().unwrap();

        assert_eq!(report.discovered, 1);
        assert_eq!(report.executed, 1);
        assert!(report.errors.is_empty());
        assert_eq!(
            browser
                .evaluate("document.getElementById('output').textContent")
                .unwrap(),
            JsValue::String("relative-dependency".into())
        );

        let requests = requests.borrow();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].src, "/modules/main.js");
        assert_eq!(requests[1].src, "https://example.test/modules/dep.js");
    }

    #[test]
    fn external_module_resolves_dependencies_against_redirected_final_url() {
        let engine = KatzEngine::new();

        let mut redirected_entry = fake_script_response(
            r#"import { message } from "./dep.js"; document.getElementById("output").textContent = message;"#,
            "text/javascript",
        );
        redirected_entry.final_url = Some("https://cdn.example.test/assets/main.js".to_owned());

        let (loader, requests) = fake_resource_loader_with_cors(
            [
                ("/redirect/main.js".to_owned(), redirected_entry),
                (
                    "https://cdn.example.test/assets/dep.js".to_owned(),
                    fake_script_response(
                        r#"export const message = "redirect-relative-dependency";"#,
                        "text/javascript",
                    ),
                ),
            ],
            true,
        );
        let recorded_fetch_options = Rc::clone(&loader.fetch_options);

        let mut browser = engine
            .parse_html_runtime_with_resource_loader(
                r#"<html><body>
                    <p id="output"></p>
                    <script type="module" crossorigin="use-credentials" src="/redirect/main.js"></script>
                </body></html>"#,
                Some("https://example.test/index.html".to_owned()),
                loader,
            )
            .unwrap();

        let report = browser.execute_inline_scripts().unwrap();

        assert_eq!(report.discovered, 1);
        assert_eq!(report.executed, 1);
        assert!(report.errors.is_empty());

        let expected_options = ScriptResourceFetchOptions {
            mode: ScriptResourceRequestMode::Cors,
            credentials_mode: ScriptResourceCredentialsMode::Include,
        };
        assert_eq!(
            recorded_fetch_options.borrow().as_slice(),
            &[expected_options, expected_options],
            "the module entry and its dependency must both use the entry credentials mode",
        );
        assert_eq!(
            browser
                .evaluate("document.getElementById('output').textContent")
                .unwrap(),
            JsValue::String("redirect-relative-dependency".into())
        );

        let requests = requests.borrow();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].src, "/redirect/main.js");
        assert_eq!(requests[1].src, "https://cdn.example.test/assets/dep.js");
    }

    #[test]
    fn external_module_dependency_failure_prevents_entry_evaluation() {
        let engine = KatzEngine::new();
        let (loader, requests) = fake_resource_loader([(
            "/modules/main.js".to_owned(),
            fake_script_response(
                r#"document.getElementById("output").textContent = "should-not-run"; import { value } from "./missing.js";"#,
                "text/javascript",
            ),
        )]);

        let mut browser = engine
            .parse_html_runtime_with_resource_loader(
                r#"<html><body>
                    <p id="output">unchanged</p>
                    <script type="module" src="/modules/main.js"></script>
                </body></html>"#,
                Some("https://example.test/index.html".to_owned()),
                loader,
            )
            .unwrap();

        let report = browser.execute_inline_scripts().unwrap();

        assert_eq!(report.discovered, 1);
        assert_eq!(report.executed, 0);
        assert_eq!(report.errors.len(), 1);
        assert!(matches!(&report.errors[0].error, JsError::Reference(_)));

        assert_eq!(
            browser
                .evaluate("document.getElementById('output').textContent")
                .unwrap(),
            JsValue::String("unchanged".into())
        );

        let requests = requests.borrow();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].src, "https://example.test/modules/missing.js");
    }

    #[test]
    fn parser_external_module_defaults_to_deferred_execution() {
        let engine = KatzEngine::new();
        let (loader, requests) = fake_resource_loader([(
            "/module.js".to_owned(),
            fake_script_response(
                r#"let moduleValue = document.getElementById("later").textContent; document.getElementById("output").textContent = moduleValue;"#,
                "text/javascript; charset=utf-8",
            ),
        )]);

        let mut browser = engine
            .parse_html_runtime_with_resource_loader(
                r#"
                <html><body>
                    <p id="output">before</p>
                    <script type="module" src="/module.js"></script>
                    <p id="later">parsed-external</p>
                </body></html>
                "#,
                Some("https://example.test/index.html".to_owned()),
                loader,
            )
            .unwrap();

        let report = browser.execute_inline_scripts().unwrap();
        assert_eq!(report.discovered, 1);
        assert_eq!(report.executed, 1);
        assert_eq!(report.skipped, 0);
        assert!(report.errors.is_empty());
        assert!(matches!(
            browser.evaluate("moduleValue"),
            Err(JsError::Reference(_))
        ));
        assert_eq!(
            browser
                .evaluate("document.getElementById('output').textContent")
                .unwrap(),
            JsValue::String("parsed-external".into())
        );
        assert_eq!(requests.borrow().len(), 1);
        assert_eq!(requests.borrow()[0].src, "/module.js");
    }

    #[test]
    fn parser_async_external_module_executes_after_delayed_completion() {
        let engine = KatzEngine::new();
        let (loader, completion, requests) = delayed_resource_loader();

        let mut browser = engine
            .parse_html_runtime_with_resource_loader(
                r#"
                <html><body>
                    <p id="output">before</p>
                    <script type="module" async defer src="/async-module.js"></script>
                    <p id="later">parsed-async</p>
                </body></html>
                "#,
                Some("https://example.test/index.html".to_owned()),
                loader,
            )
            .unwrap();

        assert_eq!(requests.borrow().len(), 1);
        assert_eq!(requests.borrow()[0].src, "/async-module.js");
        assert_eq!(
            browser
                .evaluate("document.getElementById('output').textContent")
                .unwrap(),
            JsValue::String("before".into())
        );

        let callback = completion
            .lock()
            .expect("completion lock poisoned")
            .take()
            .expect("module completion callback should be pending");

        callback(Ok(fake_script_response(
            r#"let moduleValue = document.getElementById("later").textContent; document.getElementById("output").textContent = moduleValue;"#,
            "text/javascript",
        )));

        let report = browser.process_async_script_completions();
        assert_eq!(report.discovered, 1);
        assert_eq!(report.executed, 1);
        assert_eq!(report.skipped, 0);
        assert!(report.errors.is_empty());
        assert!(matches!(
            browser.evaluate("moduleValue"),
            Err(JsError::Reference(_))
        ));
        assert_eq!(
            browser
                .evaluate("document.getElementById('output').textContent")
                .unwrap(),
            JsValue::String("parsed-async".into())
        );
    }

    #[test]
    fn javascript_mime_type_essence_accepts_legacy_x_types() {
        assert!(super::is_classic_javascript_type(Some("text/x-ecmascript")));
        assert!(super::is_classic_javascript_type(Some(
            "text/x-javascript; charset=utf-8"
        )));
    }

    #[test]
    fn parser_module_rejects_non_javascript_external_mime_type() {
        let engine = KatzEngine::new();
        let (loader, _) = fake_resource_loader([(
            "/module.json".to_owned(),
            fake_script_response("{}", "application/json"),
        )]);

        let mut browser = engine
            .parse_html_runtime_with_resource_loader(
                r#"<html><body><script type="module" src="/module.json"></script></body></html>"#,
                Some("https://example.test/index.html".to_owned()),
                loader,
            )
            .unwrap();

        let report = browser.execute_inline_scripts().unwrap();
        assert_eq!(report.discovered, 1);
        assert_eq!(report.executed, 0);
        assert_eq!(report.errors.len(), 1);
        assert!(matches!(
            &report.errors[0].error,
            JsError::Type(message) if message.contains("Unsupported external module MIME type")
        ));
    }

    #[test]
    fn parser_defer_scripts_execute_after_parsing_in_document_order() {
        let engine = KatzEngine::new();
        let (loader, requests) = fake_resource_loader([
            (
                "/first.js".to_owned(),
                fake_script_response(
                    r#"document.getElementById("output").textContent = document.getElementById("later").textContent;"#,
                    "text/javascript",
                ),
            ),
            (
                "/second.js".to_owned(),
                fake_script_response(
                    r#"document.getElementById("output").textContent = document.getElementById("output").textContent + "second";"#,
                    "text/javascript",
                ),
            ),
        ]);

        let mut browser = engine
            .parse_html_runtime_with_resource_loader(
                r#"
                <html><body>
                    <p id="output"></p>
                    <script src="/first.js" defer></script>
                    <script src="/second.js" defer></script>
                    <p id="later">parsed</p>
                </body></html>
                "#,
                Some("https://example.test/index.html".to_owned()),
                loader,
            )
            .unwrap();

        let report = browser.execute_inline_scripts().unwrap();

        assert_eq!(report.discovered, 2);
        assert_eq!(report.executed, 2);
        assert_eq!(report.skipped, 0);
        assert!(report.errors.is_empty());

        assert_eq!(
            browser
                .evaluate("document.getElementById('output').textContent")
                .unwrap(),
            JsValue::String("parsedsecond".into())
        );

        let requests = requests.borrow();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].src, "/first.js");
        assert_eq!(requests[1].src, "/second.js");
    }

    #[test]
    fn parser_async_takes_precedence_over_defer_with_synchronous_loader() {
        let engine = KatzEngine::new();
        let (loader, requests) = fake_resource_loader([(
            "/async.js".to_owned(),
            fake_script_response(
                r#"document.getElementById("output").textContent = "async";"#,
                "text/javascript",
            ),
        )]);

        let mut browser = engine
            .parse_html_runtime_with_resource_loader(
                r#"
                <html><body>
                    <p id="output"></p>
                    <script src="/async.js" async defer></script>
                    <script>
                        document.getElementById("output").textContent =
                            document.getElementById("output").textContent + "inline";
                    </script>
                    <p id="later">parsed</p>
                </body></html>
                "#,
                Some("https://example.test/index.html".to_owned()),
                loader,
            )
            .unwrap();

        let report = browser.execute_inline_scripts().unwrap();

        assert_eq!(report.discovered, 2);
        assert_eq!(report.executed, 2);
        assert_eq!(report.skipped, 0);
        assert!(report.errors.is_empty());

        assert_eq!(
            browser
                .evaluate("document.getElementById('output').textContent")
                .unwrap(),
            JsValue::String("asyncinline".into())
        );

        assert_eq!(requests.borrow().len(), 1);
    }

    #[test]
    fn parser_async_script_executes_when_delayed_resource_completes_after_parsing() {
        let engine = KatzEngine::new();
        let (loader, completion, requests) = delayed_resource_loader();

        let mut browser = engine
            .parse_html_runtime_with_resource_loader(
                r#"
                <html><body>
                    <p id="output">before</p>
                    <script async src="/delayed.js"></script>
                    <p id="later">parsed</p>
                </body></html>
                "#,
                Some("https://example.test/index.html".to_owned()),
                loader,
            )
            .unwrap();

        assert_eq!(requests.borrow().len(), 1);
        assert_eq!(requests.borrow()[0].src, "/delayed.js");

        // Parsing has returned, but the host has not completed the request.
        assert_eq!(
            browser
                .evaluate("document.getElementById('output').textContent")
                .unwrap(),
            JsValue::String("before".into())
        );

        let early_report = browser.process_async_script_completions();
        assert_eq!(early_report.discovered, 0);
        assert_eq!(early_report.executed, 0);
        assert!(early_report.errors.is_empty());

        // Simulate the host network layer completing the request later.
        let callback = completion
            .lock()
            .expect("completion lock poisoned")
            .take()
            .expect("async completion callback should be pending");

        callback(Ok(fake_script_response(
            r#"document.getElementById("output").textContent = "async-complete";"#,
            "text/javascript",
        )));

        let report = browser.process_async_script_completions();

        assert_eq!(report.discovered, 1);
        assert_eq!(report.executed, 1);
        assert_eq!(report.skipped, 0);
        assert!(report.errors.is_empty());

        assert_eq!(
            browser
                .evaluate("document.getElementById('output').textContent")
                .unwrap(),
            JsValue::String("async-complete".into())
        );
    }

    #[test]
    fn parser_async_script_cannot_use_document_write_after_parsing() {
        let engine = KatzEngine::new();
        let (loader, completion, _) = delayed_resource_loader();

        let mut browser = engine
            .parse_html_runtime_with_resource_loader(
                r#"
                <html><body>
                    <p id="output">unchanged</p>
                    <script async src="/write.js"></script>
                </body></html>
                "#,
                Some("https://example.test/index.html".to_owned()),
                loader,
            )
            .unwrap();

        let callback = completion
            .lock()
            .expect("completion lock poisoned")
            .take()
            .expect("async completion callback should be pending");

        callback(Ok(fake_script_response(
            r#"document.write('<p id="injected">unexpected</p>');"#,
            "text/javascript",
        )));

        let report = browser.process_async_script_completions();

        assert_eq!(report.discovered, 1);
        assert_eq!(report.executed, 0);
        assert_eq!(report.errors.len(), 1);

        assert_eq!(
            browser
                .evaluate("document.getElementById('injected') === null")
                .unwrap(),
            JsValue::Boolean(true)
        );
        assert_eq!(
            browser
                .evaluate("document.getElementById('output').textContent")
                .unwrap(),
            JsValue::String("unchanged".into())
        );
    }

    #[test]
    fn parser_external_classic_script_integrity_blocks_tampered_response() {
        let engine = KatzEngine::new();
        let base_url = "https://example.test/pages/index.html".to_owned();

        let good_body = r#"document.getElementById("output").textContent = "good";"#;
        let bad_body = r#"document.getElementById("output").textContent = "bad";"#;
        let metadata = test_sri_token("sha384", good_body.as_bytes());

        let (loader, _) = fake_resource_loader([
            (
                "/good.js".to_owned(),
                fake_script_response(good_body, "text/javascript"),
            ),
            (
                "/bad.js".to_owned(),
                fake_script_response(bad_body, "text/javascript"),
            ),
        ]);

        let html = format!(
            r#"
            <html><body>
                <p id="output"></p>
                <script src="/good.js" integrity="{metadata}"></script>
                <script src="/bad.js" integrity="{metadata}"></script>
                <script>
                    document.getElementById("output").textContent =
                        document.getElementById("output").textContent + "later";
                </script>
            </body></html>
            "#
        );

        let mut browser = engine
            .parse_html_runtime_with_resource_loader(&html, Some(base_url), loader)
            .unwrap();

        let report = browser.execute_inline_scripts().unwrap();

        assert_eq!(report.discovered, 3);
        assert_eq!(report.executed, 2, "SRI errors: {:?}", report.errors);
        assert_eq!(report.errors.len(), 1);
        assert!(
            format!("{:?}", report.errors[0].error).contains("Subresource integrity check failed")
        );

        assert_eq!(
            browser
                .evaluate("document.getElementById('output').textContent")
                .unwrap(),
            JsValue::String("goodlater".into())
        );
    }

    #[test]
    fn parser_external_classic_script_integrity_rejects_cross_origin_response() {
        let engine = KatzEngine::new();
        let base_url = "https://example.test/index.html".to_owned();
        let src = "https://cdn.example.test/external.js";
        let body = r#"document.getElementById("output").textContent = "cross-origin-ran";"#;
        let metadata = test_sri_token("sha256", body.as_bytes());

        let (loader, _) = fake_resource_loader([(
            src.to_owned(),
            fake_script_response(body, "text/javascript"),
        )]);

        let html = format!(
            r#"<html><body><p id="output"></p><script src="{src}" integrity="{metadata}"></script></body></html>"#
        );

        let mut browser = engine
            .parse_html_runtime_with_resource_loader(&html, Some(base_url), loader)
            .unwrap();

        let report = browser.execute_inline_scripts().unwrap();

        assert_eq!(report.executed, 0);
        assert_eq!(report.errors.len(), 1);
        assert!(format!("{:?}", report.errors[0].error).contains("requires CORS mode"));
        assert_eq!(
            browser
                .evaluate("document.getElementById('output').textContent")
                .unwrap(),
            JsValue::String(String::new())
        );
    }

    #[test]
    fn parser_deferred_classic_script_integrity_blocks_tampered_response() {
        let engine = KatzEngine::new();
        let base_url = "https://example.test/index.html".to_owned();

        let expected_body = r#"document.getElementById("output").textContent = "expected";"#;
        let actual_body = r#"document.getElementById("output").textContent = "tampered";"#;
        let metadata = test_sri_token("sha256", expected_body.as_bytes());

        let (loader, _) = fake_resource_loader([(
            "/deferred.js".to_owned(),
            fake_script_response(actual_body, "text/javascript"),
        )]);

        let html = format!(
            r#"<html><body><p id="output"></p><script defer src="/deferred.js" integrity="{metadata}"></script></body></html>"#
        );

        let mut browser = engine
            .parse_html_runtime_with_resource_loader(&html, Some(base_url), loader)
            .unwrap();

        let report = browser.execute_inline_scripts().unwrap();

        assert_eq!(report.executed, 0);
        assert_eq!(report.errors.len(), 1);
        assert!(
            format!("{:?}", report.errors[0].error).contains("Subresource integrity check failed")
        );
        assert_eq!(
            browser
                .evaluate("document.getElementById('output').textContent")
                .unwrap(),
            JsValue::String(String::new())
        );
    }

    #[test]
    fn dynamically_inserted_external_script_enforces_integrity() {
        let engine = KatzEngine::new();
        let base_url = "https://example.test/app/index.html".to_owned();
        let body = r#"document.getElementById("output").textContent = "dynamic";"#;
        let metadata = test_sri_token("sha512", body.as_bytes());

        let (loader, _) = fake_resource_loader([(
            "/dynamic-integrity.js".to_owned(),
            fake_script_response(body, "application/javascript"),
        )]);

        let mut browser = engine
            .parse_html_runtime_with_resource_loader(
                "<html><body><div id='host'></div><p id='output'></p></body></html>",
                Some(base_url),
                loader,
            )
            .unwrap();

        let insertion = format!(
            r#"
            let script = document.createElement("script");
            script.setAttribute("src", "/dynamic-integrity.js");
            script.setAttribute("integrity", "{metadata}");
            document.getElementById("host").appendChild(script);
            "#
        );

        browser.evaluate(&insertion).unwrap();

        assert_eq!(
            browser
                .evaluate("document.getElementById('output').textContent")
                .unwrap(),
            JsValue::String("dynamic".into())
        );

        let report = browser.take_dynamic_script_report();
        assert_eq!(report.discovered, 1);
        assert_eq!(report.executed, 1);
        assert!(report.errors.is_empty());
    }

    #[test]
    fn parser_module_entry_script_enforces_element_integrity() {
        let engine = KatzEngine::new();
        let base_url = "https://example.test/index.html".to_owned();

        let expected_body = "export const entryValue = 1;";
        let actual_body = "export const entryValue = 2;";
        let metadata = test_sri_token("sha384", expected_body.as_bytes());

        let (loader, _) = fake_resource_loader([(
            "/entry.js".to_owned(),
            fake_script_response(actual_body, "text/javascript"),
        )]);

        let html = format!(
            r#"<html><body><script type="module" src="/entry.js" integrity="{metadata}"></script></body></html>"#
        );

        let mut browser = engine
            .parse_html_runtime_with_resource_loader(&html, Some(base_url), loader)
            .unwrap();

        let report = browser.execute_inline_scripts().unwrap();

        assert_eq!(report.executed, 0);
        assert_eq!(report.errors.len(), 1);
        assert!(
            format!("{:?}", report.errors[0].error).contains("Subresource integrity check failed")
        );
    }

    #[test]
    fn parser_external_classic_script_runs_at_its_parser_position() {
        let engine = KatzEngine::new();
        let base_url = "https://example.test/pages/index.html".to_owned();
        let (loader, requests) = fake_resource_loader([(
            "/first.js".to_owned(),
            fake_script_response(
                r#"document.getElementById("output").textContent = "external";"#,
                "text/javascript; charset=utf-8",
            ),
        )]);

        let mut browser = engine
            .parse_html_runtime_with_resource_loader(
                r#"
                <html><body>
                    <p id="output"></p>
                    <script src="/first.js"></script>
                    <script>
                        document.getElementById("output").textContent =
                            document.getElementById("output").textContent + "inline";
                    </script>
                </body></html>
                "#,
                Some(base_url.clone()),
                loader,
            )
            .unwrap();

        let report = browser.execute_inline_scripts().unwrap();

        assert_eq!(report.discovered, 2);
        assert_eq!(report.executed, 2);
        assert_eq!(report.skipped, 0);
        assert!(report.errors.is_empty());

        assert_eq!(
            browser
                .evaluate("document.getElementById('output').textContent")
                .unwrap(),
            JsValue::String("externalinline".into())
        );

        let requests = requests.borrow();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].src, "/first.js");
        assert_eq!(requests[0].base_url.as_deref(), Some(base_url.as_str()));
        assert_eq!(requests[0].max_bytes, MAX_SCRIPT_RESOURCE_BYTES);
    }

    #[test]
    fn dynamically_inserted_external_script_runs_through_resource_loader() {
        let engine = KatzEngine::new();
        let base_url = "https://example.test/app/index.html".to_owned();
        let (loader, requests) = fake_resource_loader([(
            "/dynamic.js".to_owned(),
            fake_script_response(
                r#"document.getElementById("output").textContent = "dynamic";"#,
                "application/javascript",
            ),
        )]);

        let mut browser = engine
            .parse_html_runtime_with_resource_loader(
                "<html><body><div id='host'></div><p id='output'></p></body></html>",
                Some(base_url.clone()),
                loader,
            )
            .unwrap();

        browser
            .evaluate(
                r#"
                let script = document.createElement("script");
                script.setAttribute("src", "/dynamic.js");
                document.getElementById("host").appendChild(script);
                "#,
            )
            .unwrap();

        assert_eq!(
            browser
                .evaluate("document.getElementById('output').textContent")
                .unwrap(),
            JsValue::String("dynamic".into())
        );

        let report = browser.take_dynamic_script_report();
        assert_eq!(report.discovered, 1);
        assert_eq!(report.executed, 1);
        assert_eq!(report.skipped, 0);
        assert!(report.errors.is_empty());

        let requests = requests.borrow();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].src, "/dynamic.js");
        assert_eq!(requests[0].base_url.as_deref(), Some(base_url.as_str()));
        assert_eq!(requests[0].max_bytes, MAX_SCRIPT_RESOURCE_BYTES);
    }

    #[test]
    fn external_scripts_reject_unsupported_mime_and_oversized_bodies() {
        let engine = KatzEngine::new();
        let too_large = "x".repeat(MAX_SCRIPT_RESOURCE_BYTES + 1);
        let (loader, requests) = fake_resource_loader([
            (
                "/wrong-type.js".to_owned(),
                fake_script_response("wrongTypeRan = true;", "text/plain"),
            ),
            (
                "/too-large.js".to_owned(),
                fake_script_response(&too_large, "text/javascript"),
            ),
        ]);

        let mut browser = engine
            .parse_html_runtime_with_resource_loader(
                r#"
                <html><body>
                    <script src="/wrong-type.js"></script>
                    <script src="/too-large.js"></script>
                    <p id="output"></p>
                    <script>
                        document.getElementById("output").textContent = "later";
                    </script>
                </body></html>
                "#,
                Some("https://example.test/index.html".to_owned()),
                loader,
            )
            .unwrap();

        let report = browser.execute_inline_scripts().unwrap();

        assert_eq!(report.discovered, 3);
        assert_eq!(report.executed, 1);
        assert_eq!(report.skipped, 0);
        assert_eq!(report.errors.len(), 2);

        assert_eq!(
            browser
                .evaluate("document.getElementById('output').textContent")
                .unwrap(),
            JsValue::String("later".into())
        );

        let requests = requests.borrow();
        assert_eq!(requests.len(), 2);
        assert!(
            requests
                .iter()
                .all(|request| { request.max_bytes == MAX_SCRIPT_RESOURCE_BYTES })
        );
    }

    #[test]
    fn a_script_error_is_reported_without_blocking_later_scripts() {
        let engine = KatzEngine::new();
        let mut browser = engine
            .parse_html_runtime(
                r#"
                <html><body>
                    <p id="output"></p>
                    <script>missingKatzFunction();</script>
                    <script>document.getElementById("output").textContent = "continued";</script>
                </body></html>
                "#,
            )
            .unwrap();

        let report = browser.execute_inline_scripts().unwrap();

        assert_eq!(report.discovered, 2);
        assert_eq!(report.executed, 1);
        assert_eq!(report.skipped, 0);
        assert_eq!(report.errors.len(), 1);
        assert_eq!(report.errors[0].script_index, 1);
        assert!(matches!(report.errors[0].error, JsError::Reference(_)));
        assert_eq!(
            browser
                .evaluate("document.getElementById('output').textContent")
                .unwrap(),
            JsValue::String("continued".into())
        );
    }

    #[test]
    fn disabled_scripting_does_not_execute_inline_scripts() {
        let engine = KatzEngine::new();
        let mut browser = engine
            .parse_html_runtime_with_scripting(
                "<html><body><script>document.body.setAttribute('ran', 'yes');</script></body></html>",
                false,
            )
            .unwrap();

        let report = browser.execute_inline_scripts().unwrap();

        assert_eq!(report.discovered, 1);
        assert_eq!(report.executed, 0);
        assert_eq!(report.skipped, 1);
        assert!(report.errors.is_empty());
        assert_eq!(
            browser
                .evaluate("document.body.getAttribute('ran')")
                .unwrap(),
            JsValue::Null
        );
    }

    #[test]
    fn scripts_inside_templates_are_not_executed() {
        let engine = KatzEngine::new();
        let mut browser = engine
            .parse_html_runtime(
                "<html><body><template><script>templateRan = true;</script></template><script>document.body.setAttribute('ran', 'yes');</script></body></html>",
            )
            .unwrap();

        let report = browser.execute_inline_scripts().unwrap();

        assert_eq!(report.discovered, 1);
        assert_eq!(report.executed, 1);
        assert_eq!(
            browser
                .evaluate("document.body.getAttribute('ran')")
                .unwrap(),
            JsValue::String("yes".into())
        );
        assert!(matches!(
            browser.evaluate("templateRan"),
            Err(JsError::Reference(_))
        ));
    }

    #[test]
    fn inline_scripts_are_only_attempted_once_per_runtime() {
        let engine = KatzEngine::new();
        let mut browser = engine
            .parse_html_runtime(
                "<html><body><script>let counter = 0; counter = counter + 1;</script></body></html>",
            )
            .unwrap();

        let first = browser.execute_inline_scripts().unwrap();
        let second = browser.execute_inline_scripts().unwrap();

        assert_eq!(first.discovered, 1);
        assert_eq!(first.executed, 1);
        assert_eq!(first.skipped, 0);

        assert_eq!(second.discovered, 1);
        assert_eq!(second.executed, 0);
        assert_eq!(second.skipped, 1);

        assert_eq!(browser.evaluate("counter").unwrap(), JsValue::Number(1.0));
    }

    #[test]
    fn failed_inline_scripts_are_not_retried() {
        let engine = KatzEngine::new();
        let mut browser = engine
            .parse_html_runtime("<html><body><script>missingKatzFunction();</script></body></html>")
            .unwrap();

        let first = browser.execute_inline_scripts().unwrap();
        let second = browser.execute_inline_scripts().unwrap();

        assert_eq!(first.errors.len(), 1);
        assert_eq!(first.executed, 0);

        assert_eq!(second.errors.len(), 0);
        assert_eq!(second.skipped, 1);
        assert_eq!(second.executed, 0);
    }

    #[test]
    fn inline_scripts_execute_at_their_parser_positions() {
        let engine = KatzEngine::new();
        let mut browser = engine
            .parse_html_runtime(
                r#"<html><body><script>document.body.setAttribute("div-count-before", document.getElementsByTagName("div").length);</script><div id="later"></div><script>document.body.setAttribute("div-count-after", document.getElementsByTagName("div").length);</script></body></html>"#,
            )
            .unwrap();

        assert_eq!(
            browser
                .evaluate(r#"document.body.getAttribute("div-count-before")"#)
                .unwrap(),
            JsValue::String("0".to_owned())
        );

        assert_eq!(
            browser
                .evaluate(r#"document.body.getAttribute("div-count-after")"#)
                .unwrap(),
            JsValue::String("1".to_owned())
        );

        let report = browser.execute_inline_scripts().unwrap();
        assert_eq!(report.discovered, 2);
        assert_eq!(report.executed, 2);
        assert_eq!(report.skipped, 0);
        assert!(report.errors.is_empty());
    }

    #[test]
    fn document_write_inserts_markup_before_remaining_source() {
        let engine = KatzEngine::new();
        let mut browser = engine
            .parse_html_runtime(
                r#"<html><body><script>
                    document.write("<div id='written-first'></div>");
                    document.write("<div id='written-second'></div>");
                </script><div id="original"></div></body></html>"#,
            )
            .unwrap();

        assert_eq!(
            browser
                .evaluate(r#"document.getElementById("written-first").nextSibling.id"#)
                .unwrap(),
            JsValue::String("written-second".into())
        );

        assert_eq!(
            browser
                .evaluate(r#"document.getElementById("written-second").nextSibling.id"#)
                .unwrap(),
            JsValue::String("original".into())
        );

        let report = browser.parser_script_report().unwrap();
        assert_eq!(report.discovered, 1);
        assert_eq!(report.executed, 1);
        assert!(report.errors.is_empty());
    }

    #[test]
    fn scripts_inserted_by_document_write_execute_during_parsing() {
        let engine = KatzEngine::new();
        let mut browser = engine
            .parse_html_runtime(
                r#"<html><body><script>
                    document.write(
                        "<scr" + "ipt>document.body.setAttribute('written-script', 'executed');</scr" + "ipt>"
                    );
                </script><div id="after-written-script"></div></body></html>"#,
            )
            .unwrap();

        assert_eq!(
            browser
                .evaluate(r#"document.body.getAttribute("written-script")"#)
                .unwrap(),
            JsValue::String("executed".into())
        );

        assert_eq!(
            browser
                .evaluate(r#"document.getElementById("after-written-script").id"#)
                .unwrap(),
            JsValue::String("after-written-script".into())
        );

        let report = browser.parser_script_report().unwrap();
        assert_eq!(report.discovered, 2);
        assert_eq!(report.executed, 2);
        assert!(report.errors.is_empty());
    }

    #[test]
    fn document_write_is_rejected_outside_parser_script_execution() {
        let engine = KatzEngine::new();
        let mut browser = engine
            .parse_html_runtime("<html><body><p>Ready</p></body></html>")
            .unwrap();

        let result = browser.evaluate(r#"document.write("<p>Too late</p>")"#);

        assert!(matches!(result, Err(JsError::Type(_))));
        assert_eq!(
            browser.evaluate(r#"document.body.textContent"#).unwrap(),
            JsValue::String("Ready".into())
        );
    }

    #[test]
    fn document_open_replaces_the_document_and_discards_old_input() {
        let engine = KatzEngine::new();
        let mut browser = engine
            .parse_html_runtime(
                r#"<html><head><script>
                    document.open();
                    document.write("<!doctype html><html><head><title>Fresh</title></head><body><p id='replacement'>New document</p></body></html>");
                    document.close();
                </script></head><body><p id="old-tail">Old source</p></body></html>"#,
            )
            .unwrap();

        assert_eq!(
            browser
                .evaluate(r#"document.getElementById("replacement").textContent"#)
                .unwrap(),
            JsValue::String("New document".into())
        );

        assert_eq!(
            browser
                .evaluate(r#"document.getElementById("old-tail")"#)
                .unwrap(),
            JsValue::Null
        );

        assert_eq!(
            browser
                .evaluate("document.documentElement.tagName")
                .unwrap(),
            JsValue::String("HTML".into())
        );

        let report = browser.parser_script_report().unwrap();
        assert_eq!(report.discovered, 1);
        assert_eq!(report.executed, 1);
        assert!(report.errors.is_empty());
    }

    #[test]
    fn scripts_in_a_document_open_replacement_execute_during_parsing() {
        let engine = KatzEngine::new();
        let mut browser = engine
            .parse_html_runtime(
                r#"<html><body><script>
                    document.open();
                    document.write(
                        "<html><body><scr" + "ipt>" +
                        "document.body.setAttribute('replacement-script', 'ran');" +
                        "</scr" + "ipt></body></html>"
                    );
                    document.close();
                </script><p id="old-tail">Discard this</p></body></html>"#,
            )
            .unwrap();

        assert_eq!(
            browser
                .evaluate(r#"document.body.getAttribute("replacement-script")"#)
                .unwrap(),
            JsValue::String("ran".into())
        );

        assert_eq!(
            browser
                .evaluate(r#"document.getElementById("old-tail")"#)
                .unwrap(),
            JsValue::Null
        );

        let report = browser.parser_script_report().unwrap();
        assert_eq!(report.discovered, 2);
        assert_eq!(report.executed, 2);
        assert!(report.errors.is_empty());
    }

    #[test]
    fn nested_document_write_calls_preserve_parser_insertion_order() {
        let engine = KatzEngine::new();
        let mut browser = engine
            .parse_html_runtime(
                r#"<html><body><script>
                    document.write(
                        "<scr" + "ipt>" +
                        "document.write('<span id=first>first</span>');" +
                        "document.write('<scr' + 'ipt>document.write(\"<b id=deep>deep</b>\")</scr' + 'ipt>');" +
                        "document.write('<span id=last>last</span>');" +
                        "</scr" + "ipt>"
                    );
                    document.write("<p id=outer-tail>tail</p>");
                </script><p id="original">original</p></body></html>"#,
            )
            .unwrap();

        assert_eq!(
            browser
                .evaluate(r#"document.getElementById("first").nextSibling.tagName"#)
                .unwrap(),
            JsValue::String("SCRIPT".into())
        );

        assert_eq!(
            browser
                .evaluate(r#"document.getElementById("first").nextSibling.nextSibling.id"#)
                .unwrap(),
            JsValue::String("deep".into())
        );

        assert_eq!(
            browser
                .evaluate(r#"document.getElementById("deep").nextSibling.id"#)
                .unwrap(),
            JsValue::String("last".into())
        );

        assert_eq!(
            browser
                .evaluate(r#"document.getElementById("last").nextSibling.id"#)
                .unwrap(),
            JsValue::String("outer-tail".into())
        );

        assert_eq!(
            browser
                .evaluate(r#"document.getElementById("outer-tail").nextSibling.id"#)
                .unwrap(),
            JsValue::String("original".into())
        );

        let report = browser.parser_script_report().unwrap();
        assert_eq!(report.discovered, 3);
        assert_eq!(report.executed, 3);
        assert!(report.errors.is_empty());
    }

    #[test]
    fn document_close_remains_effective_in_nested_parser_scripts() {
        let engine = KatzEngine::new();
        let mut browser = engine
            .parse_html_runtime(
                r#"<html><body><script>
                    document.open();
                    document.write(
                        "<html><body><scr" + "ipt>" +
                        "document.write(\"<p id='late-after-close'>Late</p>\");" +
                        "</scr" + "ipt>" +
                        "<p id='already-written'>Visible</p></body></html>"
                    );
                    document.close();
                </script><p id="old-tail">Discard this</p></body></html>"#,
            )
            .unwrap();

        assert_eq!(
            browser
                .evaluate(r#"document.getElementById("already-written").textContent"#)
                .unwrap(),
            JsValue::String("Visible".into())
        );

        assert_eq!(
            browser
                .evaluate(r#"document.getElementById("late-after-close")"#)
                .unwrap(),
            JsValue::Null
        );

        assert_eq!(
            browser
                .evaluate(r#"document.getElementById("old-tail")"#)
                .unwrap(),
            JsValue::Null
        );

        let report = browser.parser_script_report().unwrap();
        assert_eq!(report.discovered, 2);
        assert_eq!(report.executed, 2);
        assert!(report.errors.is_empty());
    }

    #[test]
    fn document_open_reopens_a_closed_stream_from_a_nested_script() {
        let engine = KatzEngine::new();
        let mut browser = engine
            .parse_html_runtime(
                r#"<html><body><script>
                    document.open();
                    document.write(
                        "<html><body><scr" + "ipt>" +
                        "document.open();" +
                        "document.write('<p id=second-generation>Fresh</p>');" +
                        "document.close();" +
                        "</scr" + "ipt>" +
                        "<p id=discarded-generation>Discard</p></body></html>"
                    );
                    document.close();
                </script><p id="old-tail">Discard this</p></body></html>"#,
            )
            .unwrap();

        assert_eq!(
            browser
                .evaluate(r#"document.getElementById("second-generation").textContent"#)
                .unwrap(),
            JsValue::String("Fresh".into())
        );

        assert_eq!(
            browser
                .evaluate(r#"document.getElementById("discarded-generation")"#)
                .unwrap(),
            JsValue::Null
        );

        assert_eq!(
            browser
                .evaluate(r#"document.getElementById("old-tail")"#)
                .unwrap(),
            JsValue::Null
        );

        let report = browser.parser_script_report().unwrap();
        assert_eq!(report.discovered, 2);
        assert_eq!(report.executed, 2);
        assert!(report.errors.is_empty());
    }

    #[test]
    fn document_close_stops_additional_writes_from_the_current_script() {
        let engine = KatzEngine::new();
        let mut browser = engine
            .parse_html_runtime(
                r#"<html><body><script>
                    document.open();
                    document.write("<html><body><p id='before-close'>Visible</p></body></html>");
                    document.close();
                    document.write("<p id='after-close'>Ignored</p>");
                </script><p id="old-tail">Discard this</p></body></html>"#,
            )
            .unwrap();

        assert_eq!(
            browser
                .evaluate(r#"document.getElementById("before-close").textContent"#)
                .unwrap(),
            JsValue::String("Visible".into())
        );

        assert_eq!(
            browser
                .evaluate(r#"document.getElementById("after-close")"#)
                .unwrap(),
            JsValue::Null
        );

        let report = browser.parser_script_report().unwrap();
        assert_eq!(report.discovered, 1);
        assert_eq!(report.executed, 1);
        assert!(report.errors.is_empty());
    }

    #[test]
    fn document_open_and_close_are_rejected_outside_parser_execution() {
        let engine = KatzEngine::new();
        let mut browser = engine
            .parse_html_runtime("<html><body><p>Ready</p></body></html>")
            .unwrap();

        assert!(matches!(
            browser.evaluate("document.open()"),
            Err(JsError::Type(_))
        ));

        assert!(matches!(
            browser.evaluate("document.close()"),
            Err(JsError::Type(_))
        ));

        assert_eq!(
            browser.evaluate("document.body.textContent").unwrap(),
            JsValue::String("Ready".into())
        );
    }

    #[test]
    fn unterminated_parser_script_is_not_executed_by_a_later_scan() {
        let engine = KatzEngine::new();
        let mut browser = engine
            .parse_html_runtime(
                "<html><body><script>document.body.setAttribute('unfinished-ran', 'yes')",
            )
            .unwrap();

        // No closing script tag means the parser never prepares or executes it.
        let parser_report = browser.execute_inline_scripts().unwrap();
        assert_eq!(parser_report.discovered, 0);
        assert_eq!(parser_report.executed, 0);
        assert!(parser_report.errors.is_empty());

        // A later scan discovers the DOM node but must not execute it.
        let later_report = browser.execute_inline_scripts().unwrap();
        assert_eq!(later_report.discovered, 1);
        assert_eq!(later_report.skipped, 1);
        assert_eq!(later_report.executed, 0);
        assert!(later_report.errors.is_empty());

        assert_eq!(
            browser
                .evaluate(r#"document.body.getAttribute("unfinished-ran")"#)
                .unwrap(),
            JsValue::Null
        );
    }

    #[test]
    fn engine_parses_html() {
        let engine = KatzEngine::new();
        let document = engine.parse_html("<h1>Katz Browser</h1>");

        assert!(document.node_count() >= 3);
    }

    #[test]
    fn javascript_can_create_nodes_mutate_attributes_and_read_text() {
        let engine = KatzEngine::new();
        let mut browser = engine.new_dom_runtime().unwrap();

        let result = browser
            .evaluate(
                r#"
                let main = document.createElement("main");
                let paragraph = document.createElement("p");
                paragraph.setAttribute("id", "greeting");
                paragraph.setAttribute("class", "welcome");
                paragraph.textContent = "Hello from Katz";
                main.appendChild(paragraph);
                document.appendChild(main);
                document.getElementById("greeting").textContent;
                "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::String("Hello from Katz".into()));

        let document = browser.document();
        let main = document.get(document.root()).unwrap().children()[0];
        let paragraph = document.get(main).unwrap().children()[0];
        assert_eq!(
            document.get_attribute(paragraph, "class").unwrap(),
            Some("welcome")
        );
    }

    #[test]
    fn element_style_supports_feature_detection_and_cssom_operations() {
        let engine = KatzEngine::new();
        let mut browser = engine
            .parse_html_runtime("<html><body><div id='target'></div></body></html>")
            .unwrap();

        let result = browser
            .evaluate(
                r#"
                const element = document.getElementById("target");
                const style = element.style;
                const sameReference = style === element.style;
                const featureDetection =
                    ("transition" in style) &&
                    ("webkitTransform" in document.documentElement.style);

                style.color = "red";
                style.backgroundColor = "rgb(1, 2, 3)";
                style.setProperty("--app-accent", "tomato");
                style.setProperty("transform", "translateX(1px)", "important");

                sameReference &&
                    featureDetection &&
                    style.color === "red" &&
                    style.backgroundColor === "rgb(1, 2, 3)" &&
                    style.getPropertyValue("--app-accent") === "tomato" &&
                    style.getPropertyPriority("transform") === "important" &&
                    style.item(0) === "color" &&
                    style.length === 4 &&
                    style.removeProperty("color") === "red" &&
                    style.color === "";
                "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::Boolean(true));
    }

    #[test]
    fn get_computed_style_exposes_read_only_values_on_window_and_global() {
        #[derive(Debug)]
        struct FixedComputedStyleResolver;

        impl ComputedStyleResolver for FixedComputedStyleResolver {
            fn resolve(
                &self,
                _document: &Document,
                _node_id: NodeId,
            ) -> Result<Vec<(String, String)>, JsError> {
                Ok(vec![
                    ("color".to_owned(), "rgb(1, 2, 3)".to_owned()),
                    ("background-color".to_owned(), "blue".to_owned()),
                ])
            }
        }

        let engine = KatzEngine::new();
        let mut browser = engine
            .parse_html_runtime_with_computed_style_resolver(
                "<html><body><div id='target'></div></body></html>",
                Rc::new(FixedComputedStyleResolver),
            )
            .unwrap();

        let result = browser
            .evaluate(
                r#"
            const element = document.getElementById("target");
            const style = window.getComputedStyle(element);
            let readOnly = false;
            try { style.color = "red"; } catch (error) { readOnly = true; }

            window.getComputedStyle === getComputedStyle &&
                style.color === "rgb(1, 2, 3)" &&
                style.backgroundColor === "blue" &&
                style.getPropertyValue("background-color") === "blue" &&
                style.getPropertyPriority("color") === "" &&
                style.length === 2 &&
                style.item(0) === "color" &&
                readOnly;
            "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::Boolean(true));
    }

    #[test]
    fn element_style_stays_synchronized_with_the_style_attribute() {
        let engine = KatzEngine::new();
        let mut browser = engine
            .parse_html_runtime("<html><body><div id='target'></div></body></html>")
            .unwrap();

        let result = browser
            .evaluate(
                r#"
                const element = document.getElementById("target");
                const style = element.style;

                element.setAttribute(
                    "style",
                    "display: block; transition: opacity 1s;"
                );

                const attributeToStyle =
                    style.display === "block" &&
                    style.transition === "opacity 1s";

                style.cssText = "color: blue;";
                const styleToAttribute =
                    element.getAttribute("style") === "color: blue;";

                element.removeAttribute("style");

                attributeToStyle &&
                    styleToAttribute &&
                    style.cssText === "" &&
                    style.length === 0 &&
                    !element.hasAttribute("style") &&
                    style === element.style;
                "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::Boolean(true));
    }

    #[test]
    fn window_location_exposes_the_document_url() {
        let engine = KatzEngine::new();
        let mut browser = engine
            .dom_runtime(
                Document::new(),
                true,
                Some("https://example.test:8443/path/page.html?mode=demo&x=1#section".to_owned()),
                None,
                None,
            )
            .unwrap();

        let result = browser
            .evaluate(
                r##"
                typeof location === "object"
                    && location === window.location
                    && location.href === "https://example.test:8443/path/page.html?mode=demo&x=1#section"
                    && location.origin === "https://example.test:8443"
                    && location.protocol === "https:"
                    && location.host === "example.test:8443"
                    && location.hostname === "example.test"
                    && location.port === "8443"
                    && location.pathname === "/path/page.html"
                    && location.search === "?mode=demo&x=1"
                    && location.hash === "#section"
                    && location.toString() === location.href;
                "##,
            )
            .unwrap();

        assert_eq!(result, JsValue::Boolean(true));
    }

    #[test]
    fn query_selector_all_returns_static_iterable_results_and_lang_reflects_attribute() {
        let engine = KatzEngine::new();
        let mut browser = engine
            .parse_html_runtime(
                "<html><body><main>\
                 <p id='welcome' class='welcome featured'>Hello</p>\
                 <p id='other'>Other</p>\
                 </main></body></html>",
            )
            .unwrap();

        let result = browser
            .evaluate(
                r#"
                let matches = document.querySelectorAll("p.welcome, p#other");
                let first = matches[0];
                first.lang = "en";
                document.body.appendChild(document.createElement("p"));
                let copied = [...matches];

                matches.length == 2
                    && matches.item(0) == first
                    && copied.length == 2
                    && copied[1].id == "other"
                    && first.lang == "en"
                    && first.getAttribute("lang") == "en";
                "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::Boolean(true));
    }

    #[test]
    fn query_selector_and_create_element_ns_support_svg_and_mathml() {
        let engine = KatzEngine::new();
        let mut browser = engine
            .parse_html_runtime("<html><body><p id='welcome'>Hello</p></body></html>")
            .unwrap();

        let result = browser
            .evaluate(
                r#"
            const selected = document.querySelector('#welcome');
            const missing = document.querySelector(".missing");

            const svg = document.createElementNS(
                "http://www.w3.org/2000/svg",
                "svg"
            );
            const path = document.createElementNS(
                "http://www.w3.org/2000/svg",
                "path"
            );
            svg.appendChild(path);
            document.body.appendChild(svg);

            const math = document.createElementNS(
                "http://www.w3.org/1998/Math/MathML",
                "math"
            );
            document.body.appendChild(math);

            selected.id === "welcome"
                && missing === null
                && document.querySelector("svg") === svg
                && svg.firstChild === path;
            "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::Boolean(true));

        fn contains_namespace_tag(
            document: &katz_dom::Document,
            id: katz_dom::NodeId,
            namespace: katz_dom::ElementNamespace,
            tag_name: &str,
        ) -> bool {
            let Some(node) = document.get(id) else {
                return false;
            };

            if node.element().is_some_and(|element| {
                element.namespace == namespace && element.tag_name == tag_name
            }) {
                return true;
            }

            node.children()
                .iter()
                .any(|child| contains_namespace_tag(document, *child, namespace, tag_name))
        }

        let document = browser.document();
        let root = document.root();

        assert!(contains_namespace_tag(
            &document,
            root,
            katz_dom::ElementNamespace::Svg,
            "svg",
        ));
        assert!(contains_namespace_tag(
            &document,
            root,
            katz_dom::ElementNamespace::Svg,
            "path",
        ));
        assert!(contains_namespace_tag(
            &document,
            root,
            katz_dom::ElementNamespace::MathMl,
            "math",
        ));
    }

    #[test]
    fn query_selector_all_supports_descendant_combinators_and_selector_lists() {
        let engine = KatzEngine::new();
        let mut browser = engine
            .parse_html_runtime(
                "<html><body>\
                 <div class='gb_L' id='outer'>\
                   <div class='wrapper'><button class='gb_C' id='first'></button></div>\
                   <button class='gb_C' id='second'></button>\
                 </div>\
                 <div class='other'><button class='gb_C' id='outside'></button></div>\
                 <div class='gb_L'><section><div class='gb_C' id='third'></div></section></div>\
                 </body></html>",
            )
            .unwrap();

        let result = browser
            .evaluate(
                r#"
                const matches = document.querySelectorAll(".gb_L .gb_C");
                const deep = document.querySelectorAll("body .gb_L .gb_C");
                const combined = document.querySelectorAll(
                    ".gb_L .gb_C, .other .gb_C"
                );

                matches.length === 3
                    && matches[0].id === "first"
                    && matches[1].id === "second"
                    && matches[2].id === "third"
                    && deep.length === 3
                    && combined.length === 4;
                "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::Boolean(true));
    }

    #[test]
    fn query_selector_all_supports_attribute_selectors() {
        let engine = KatzEngine::new();
        let mut browser = engine
            .parse_html_runtime(
                "<html><body>\
                 <script id='polymer' src='/scripts/webcomponents-lite.js?v=1'></script>\
                 <div id='tokens' data-role='alpha beta' data-lang='en-US'\
                      data-start='prefix-middle' data-end='middle-suffix'\
                      data-exact='MiXeD' data-empty=''></div>\
                 <div id='absent'></div>\
                 </body></html>",
            )
            .unwrap();

        let result = browser
            .evaluate(
                r#"
                const substring = document.querySelectorAll(
                    'script[src*="webcomponents-lite.js"]'
                );
                const exists = document.querySelectorAll('[data-role]');
                const token = document.querySelectorAll('[data-role~="beta"]');
                const dash = document.querySelectorAll('[data-lang|="en"]');
                const prefix = document.querySelectorAll('[data-start^="prefix"]');
                const suffix = document.querySelectorAll('[data-end$="suffix"]');
                const exact = document.querySelectorAll('[data-exact="MiXeD"]');
                const wrongCase = document.querySelectorAll('[data-exact="mixed"]');
                const insensitive = document.querySelectorAll('[data-exact="mixed" i]');
                const empty = document.querySelectorAll('[data-empty=""]');
                const emptyExists = document.querySelectorAll('[data-empty]');
                const missing = document.querySelectorAll('[data-missing]');

                substring.length === 1
                    && substring[0].id === 'polymer'
                    && exists.length === 1
                    && token.length === 1
                    && dash.length === 1
                    && prefix.length === 1
                    && suffix.length === 1
                    && exact.length === 1
                    && wrongCase.length === 0
                    && insensitive.length === 1
                    && empty.length === 1
                    && emptyExists.length === 1
                    && missing.length === 0;
                "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::Boolean(true));
    }

    #[test]
    fn query_selector_all_rejects_unsupported_combinators() {
        let engine = KatzEngine::new();
        let mut browser = engine.new_dom_runtime().unwrap();

        assert!(matches!(
            browser.evaluate(r#"document.querySelectorAll("main > p")"#),
            Err(JsError::Type(_))
        ));
    }

    #[test]
    fn prepend_expands_document_fragments_and_preserves_text_argument_order() {
        let engine = KatzEngine::new();
        let mut browser = engine
            .parse_html_runtime("<html><body></body></html>")
            .unwrap();

        let result = browser
            .evaluate(
                r#"
                let host = document.createElement("main");
                let existing = document.createElement("u");
                host.appendChild(existing);
                document.body.appendChild(host);

                let fragment = document.createDocumentFragment();
                let first = document.createElement("i");
                let second = document.createElement("b");
                fragment.appendChild(first);
                fragment.appendChild(second);

                host.prepend(fragment, "x", "y");

                host.childNodes.length == 5
                    && host.childNodes[0] == first
                    && host.childNodes[1] == second
                    && host.childNodes[2].nodeType == 3
                    && host.childNodes[2].textContent == "x"
                    && host.childNodes[3].nodeType == 3
                    && host.childNodes[3].textContent == "y"
                    && host.childNodes[4] == existing
                    && fragment.childNodes.length == 0;
                "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::Boolean(true));
    }

    #[test]
    fn insert_adjacent_html_supports_all_positions_and_prepend_preserves_order() {
        let engine = KatzEngine::new();
        let mut browser = engine
            .parse_html_runtime(
                "<html><body><div id='box'><i id='first'>one</i></div></body></html>",
            )
            .unwrap();

        let result = browser
            .evaluate(
                r#"
                let box = document.getElementById("box");

                box.insertAdjacentHTML("afterbegin", "<b id='top'>top</b>");
                box.insertAdjacentHTML("beforeend", "<b id='bottom'>bottom</b>");

                let top = document.getElementById("top");
                top.insertAdjacentHTML("beforebegin", "<em id='before'>before</em>");
                top.insertAdjacentHTML("afterend", "<em id='after'>after</em>");

                let strong = document.createElement("strong");
                strong.textContent = "strong";
                box.prepend("start", strong);

                box.children.length == 6
                    && box.firstChild.textContent == "start"
                    && box.childNodes[1] == strong
                    && box.children[0] == strong
                    && box.children[1].id == "before"
                    && box.children[2].id == "top"
                    && box.children[3].id == "after"
                    && box.children[4].id == "first"
                    && box.children[5].id == "bottom"
                    && box.textContent == "startstrongbeforetopafteronebottom";
                "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::Boolean(true));
    }

    #[test]
    fn insert_adjacent_html_scripts_remain_inert_after_being_moved() {
        let engine = KatzEngine::new();
        let mut browser = engine
            .parse_html_runtime("<html><body><div id='host'></div></body></html>")
            .unwrap();

        let result = browser
            .evaluate(
                r#"
                let host = document.getElementById("host");
                host.insertAdjacentHTML(
                    "beforeend",
                    "<script>document.body.setAttribute('inert-ran', 'yes')</script>"
                );

                let insertedScript = host.firstChild;
                document.body.appendChild(insertedScript);

                document.body.getAttribute("inert-ran") == null;
                "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::Boolean(true));
    }

    #[test]
    fn parsed_document_is_shared_with_javascript_and_attribute_changes_persist() {
        let engine = KatzEngine::new();
        let mut browser = engine
            .parse_html_runtime("<html><body><p id='target'>before</p></body></html>")
            .unwrap();

        let result = browser
            .evaluate(
                "document.body.firstChild.textContent = 'after'; \
                 document.getElementById('target').getAttribute('id');",
            )
            .unwrap();

        assert_eq!(result, JsValue::String("target".into()));
        assert_eq!(
            browser
                .evaluate("document.getElementById('target').textContent")
                .unwrap(),
            JsValue::String("after".into())
        );
    }

    #[test]
    fn node_methods_move_and_remove_children_and_preserve_node_identity() {
        let engine = KatzEngine::new();
        let mut browser = engine.new_dom_runtime().unwrap();

        let result = browser
            .evaluate(
                r#"
                let parent = document.createElement("div");
                let child = document.createElement("span");
                parent.appendChild(child);
                document.appendChild(parent);
                let removed = parent.removeChild(child);
                removed == child;
                "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::Boolean(true));
    }

    #[test]
    fn child_nodes_is_live_indexed_and_preserves_node_identity() {
        let engine = KatzEngine::new();
        let mut browser = engine.new_dom_runtime().unwrap();

        let result = browser
            .evaluate(
                r#"
                let first = document.createElement("main");
                document.appendChild(first);
                let children = document.childNodes;
                let cachedFirst = children.item(0);
                let second = document.createTextNode("tail");
                document.appendChild(second);
                children.length == 2
                    && children[1] == second
                    && children.item(0) == cachedFirst
                    && children == document.childNodes;
                "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::Boolean(true));
    }

    #[test]
    fn sibling_and_parent_element_navigation_tracks_tree_mutations() {
        let engine = KatzEngine::new();
        let mut browser = engine.new_dom_runtime().unwrap();

        let result = browser
            .evaluate(
                r#"
                let parent = document.createElement("div");
                let first = document.createElement("span");
                let second = document.createElement("b");
                parent.appendChild(first);
                parent.appendChild(second);
                document.appendChild(parent);
                first.nextSibling == second
                    && second.previousSibling == first
                    && first.parentElement == parent
                    && parent.parentElement == null
                    && second.nextSibling == null;
                "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::Boolean(true));
    }

    #[test]
    fn contains_and_replace_child_update_the_shared_dom() {
        let engine = KatzEngine::new();
        let mut browser = engine.new_dom_runtime().unwrap();

        let result = browser
            .evaluate(
                r#"
                let parent = document.createElement("div");
                let oldChild = document.createElement("i");
                let newChild = document.createElement("strong");
                parent.appendChild(oldChild);
                document.appendChild(parent);
                let containedBefore = parent.contains(oldChild);
                let returned = parent.replaceChild(newChild, oldChild);
                containedBefore
                    && returned == oldChild
                    && parent.firstChild == newChild
                    && parent.contains(newChild)
                    && !parent.contains(oldChild)
                    && !parent.contains(null);
                "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::Boolean(true));
        assert_eq!(
            browser
                .evaluate("document.firstChild.firstChild.nodeName")
                .unwrap(),
            JsValue::String("STRONG".into())
        );
    }

    #[test]
    fn replacing_a_node_with_itself_is_a_no_op() {
        let engine = KatzEngine::new();
        let mut browser = engine.new_dom_runtime().unwrap();

        let result = browser
            .evaluate(
                r#"
                let parent = document.createElement("div");
                let child = document.createElement("span");
                parent.appendChild(child);
                document.appendChild(parent);
                parent.replaceChild(child, child) == child
                    && parent.firstChild == child
                    && parent.childNodes.length == 1;
                "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::Boolean(true));
    }

    #[test]
    fn tag_and_class_collections_are_live_and_preserve_node_identity() {
        let engine = KatzEngine::new();
        let mut browser = engine.new_dom_runtime().unwrap();

        let result = browser
            .evaluate(
                r#"
                let root = document.createElement("section");
                let first = document.createElement("p");
                first.className = "tile selected";
                root.appendChild(first);
                document.appendChild(root);

                let tags = root.getElementsByTagName("p");
                let tiles = root.getElementsByClassName("tile");
                let cachedFirst = tags.item(0);

                let second = document.createElement("p");
                second.className = "tile";
                root.appendChild(second);

                tags.length == 2
                    && tags[1] == second
                    && tags.item(0) == cachedFirst
                    && tiles.length == 2
                    && document.getElementsByClassName("selected").length == 1
                    && root.getElementsByTagName("*").length == 2;
                "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::Boolean(true));
    }

    #[test]
    fn comments_and_document_fragments_are_created_and_inserted_correctly() {
        let engine = KatzEngine::new();
        let mut browser = engine.new_dom_runtime().unwrap();

        let result = browser
            .evaluate(
                r#"
                let parent = document.createElement("main");
                let tail = document.createElement("footer");
                parent.appendChild(tail);
                document.appendChild(parent);

                let fragment = document.createDocumentFragment();
                let first = document.createElement("p");
                let comment = document.createComment("marker");
                fragment.appendChild(first);
                fragment.appendChild(comment);
                parent.insertBefore(fragment, tail);

                let replacement = document.createDocumentFragment();
                let strong = document.createElement("strong");
                replacement.appendChild(strong);
                let removed = parent.replaceChild(replacement, first);

                removed == first
                    && fragment.childNodes.length == 0
                    && replacement.childNodes.length == 0
                    && parent.childNodes.length == 3
                    && parent.childNodes[0] == strong
                    && parent.childNodes[1] == comment
                    && parent.childNodes[2] == tail
                    && comment.nodeType == 8
                    && comment.data == "marker";
                "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::Boolean(true));
    }

    #[test]
    fn fragment_insertion_rejects_cycles_without_partially_moving_children() {
        let engine = KatzEngine::new();
        let mut browser = engine.new_dom_runtime().unwrap();

        browser
            .evaluate(
                r#"
                let fragment = document.createDocumentFragment();
                let child = document.createElement("section");
                let parent = document.createElement("main");
                fragment.appendChild(child);
                child.appendChild(parent);
                "#,
            )
            .unwrap();

        assert!(matches!(
            browser.evaluate("parent.appendChild(fragment);"),
            Err(JsError::Type(_))
        ));

        let result = browser
            .evaluate(
                "fragment.childNodes.length == 1 \
                 && fragment.firstChild == child \
                 && child.firstChild == parent \
                 && parent.childNodes.length == 0;",
            )
            .unwrap();

        assert_eq!(result, JsValue::Boolean(true));
    }

    #[test]
    fn invalid_dom_method_arguments_are_rejected_without_mutating_the_tree() {
        let engine = KatzEngine::new();
        let mut browser = engine.new_dom_runtime().unwrap();

        assert!(matches!(
            browser.evaluate("let parent = document.createElement('div'); parent.appendChild(42);"),
            Err(JsError::Type(_))
        ));
        assert_eq!(browser.document().node_count(), 2);
    }
}

#[cfg(test)]
mod browser_global_object_tests {
    use super::*;

    #[test]
    fn window_self_and_global_this_share_object_identity() {
        let mut browser = KatzEngine
            .dom_runtime(Document::new(), true, None, None, None)
            .unwrap();

        assert_eq!(
            browser
                .evaluate("window === self && self === globalThis && window.window === window")
                .unwrap(),
            JsValue::Boolean(true)
        );
    }

    #[test]
    fn window_exposes_the_existing_document_and_navigator_objects() {
        let mut browser = KatzEngine
            .dom_runtime(Document::new(), true, None, None, None)
            .unwrap();

        assert_eq!(
            browser
                .evaluate("window.document === document && window.navigator === navigator")
                .unwrap(),
            JsValue::Boolean(true)
        );
    }

    #[test]
    fn navigator_exposes_a_non_trident_user_agent() {
        let mut browser = KatzEngine
            .dom_runtime(Document::new(), true, None, None, None)
            .unwrap();

        assert_eq!(
            browser
                .evaluate(
                    "typeof navigator.userAgent === 'string' &&                      navigator.userAgent.match('Trident') === null"
                )
                .unwrap(),
            JsValue::Boolean(true)
        );
    }

    #[test]
    fn window_accepts_and_preserves_writable_properties() {
        let mut browser = KatzEngine
            .dom_runtime(Document::new(), true, None, None, None)
            .unwrap();

        browser
            .evaluate("window.customValue = 42; window.onload = function() { return 7; };")
            .unwrap();

        assert_eq!(
            browser.evaluate("window.customValue").unwrap(),
            JsValue::Number(42.0)
        );

        assert_eq!(
            browser.evaluate("window.onload()").unwrap(),
            JsValue::Number(7.0)
        );
    }

    #[test]
    fn window_protects_its_core_aliases() {
        let mut browser = KatzEngine
            .dom_runtime(Document::new(), true, None, None, None)
            .unwrap();

        assert!(browser.evaluate("window.document = null").is_err());
        assert!(browser.evaluate("window.self = null").is_err());

        assert_eq!(
            browser.evaluate("window.document === document").unwrap(),
            JsValue::Boolean(true)
        );
    }
}

#[cfg(test)]
mod dom_timer_tests {
    use super::*;

    #[test]
    fn timer_functions_are_shared_by_window_and_global_scope() {
        let mut browser = KatzEngine.new_dom_runtime().unwrap();

        let value = browser
            .evaluate(
                "typeof setTimeout === 'function' && \
                 typeof clearTimeout === 'function' && \
                 typeof setInterval === 'function' && \
                 typeof clearInterval === 'function' && \
                 window.setTimeout === setTimeout && \
                 window.clearTimeout === clearTimeout && \
                 window.setInterval === setInterval && \
                 window.clearInterval === clearInterval && \
                 typeof requestAnimationFrame === 'function' && \
                 typeof cancelAnimationFrame === 'function' && \
                 window.requestAnimationFrame === requestAnimationFrame && \
                 window.cancelAnimationFrame === cancelAnimationFrame",
            )
            .unwrap();

        assert_eq!(value, JsValue::Boolean(true));
    }

    #[test]
    fn animation_frame_invokes_callback_with_monotonic_timestamp() {
        let mut browser = KatzEngine.new_dom_runtime().unwrap();

        browser
            .evaluate(
                "window.frameCallbackCount = 0; \
                 window.frameTimestamp = -1; \
                 window.frameId = requestAnimationFrame(function(timestamp) { \
                     window.frameCallbackCount++; \
                     window.frameTimestamp = timestamp; \
                 });",
            )
            .unwrap();

        assert!(browser.next_timer_deadline().is_some());

        std::thread::sleep(Duration::from_millis(25));
        let report = browser.process_due_timers();

        assert_eq!(report.executed, 1);
        assert!(report.errors.is_empty());
        assert_eq!(
            browser.evaluate("window.frameCallbackCount").unwrap(),
            JsValue::Number(1.0)
        );

        match browser.evaluate("window.frameTimestamp").unwrap() {
            JsValue::Number(timestamp) => {
                assert!(timestamp.is_finite());
                assert!(timestamp > 0.0);
            }
            other => panic!("Expected numeric animation-frame timestamp, got {other:?}"),
        }

        assert!(browser.next_timer_deadline().is_none());
    }

    #[test]
    fn cancel_animation_frame_prevents_callback_execution() {
        let mut browser = KatzEngine.new_dom_runtime().unwrap();

        browser
            .evaluate(
                "window.frameCallbackRan = false; \
                 var frameId = requestAnimationFrame(function() { \
                     window.frameCallbackRan = true; \
                 }); \
                 cancelAnimationFrame(frameId);",
            )
            .unwrap();

        let report = browser.process_due_timers();

        assert_eq!(report.executed, 0);
        assert!(report.errors.is_empty());
        assert_eq!(
            browser.evaluate("window.frameCallbackRan").unwrap(),
            JsValue::Boolean(false)
        );
        assert!(browser.next_timer_deadline().is_none());
    }

    #[test]
    fn timeout_invokes_callback_with_additional_arguments() {
        let mut browser = KatzEngine.new_dom_runtime().unwrap();

        browser
            .evaluate(
                "window.timerResult = 0; \
                 setTimeout(function(left, right) { \
                     window.timerResult = left + right; \
                 }, 0, 19, 23);",
            )
            .unwrap();

        let report = browser.process_due_timers();
        assert_eq!(report.executed, 1);
        assert!(report.errors.is_empty());
        assert_eq!(
            browser.evaluate("window.timerResult").unwrap(),
            JsValue::Number(42.0)
        );
        assert!(browser.next_timer_deadline().is_none());
    }

    #[test]
    fn either_clear_function_cancels_either_timer_kind() {
        let mut browser = KatzEngine.new_dom_runtime().unwrap();

        browser
            .evaluate(
                "window.timerResult = 0; \
                 var timeoutId = setTimeout(function() { window.timerResult = 1; }, 0); \
                 clearInterval(timeoutId); \
                 var intervalId = setInterval(function() { window.timerResult = 2; }, 1); \
                 clearTimeout(intervalId);",
            )
            .unwrap();

        let report = browser.process_due_timers();
        assert_eq!(report.executed, 0);
        assert!(report.errors.is_empty());
        assert_eq!(
            browser.evaluate("window.timerResult").unwrap(),
            JsValue::Number(0.0)
        );
        assert!(browser.next_timer_deadline().is_none());
    }

    #[test]
    fn interval_can_clear_itself_during_its_callback() {
        let mut browser = KatzEngine.new_dom_runtime().unwrap();

        browser
            .evaluate(
                "window.intervalCount = 0; \
                 window.intervalId = setInterval(function() { \
                     window.intervalCount++; \
                     clearInterval(window.intervalId); \
                 }, 1);",
            )
            .unwrap();

        std::thread::sleep(Duration::from_millis(5));
        let first = browser.process_due_timers();
        assert_eq!(first.executed, 1);
        assert!(first.errors.is_empty());

        std::thread::sleep(Duration::from_millis(3));
        let second = browser.process_due_timers();
        assert_eq!(second.executed, 0);
        assert_eq!(
            browser.evaluate("window.intervalCount").unwrap(),
            JsValue::Number(1.0)
        );
        assert!(browser.next_timer_deadline().is_none());
    }

    #[test]
    fn timer_callback_errors_do_not_block_other_due_timers() {
        let mut browser = KatzEngine.new_dom_runtime().unwrap();

        browser
            .evaluate(
                "window.timerCompleted = false; \
                 setTimeout(function() { throw new Error('timer failure'); }, 0); \
                 setTimeout(function() { window.timerCompleted = true; }, 0);",
            )
            .unwrap();

        let report = browser.process_due_timers();
        assert_eq!(report.executed, 2);
        assert_eq!(report.errors.len(), 1);
        assert_eq!(
            browser.evaluate("window.timerCompleted").unwrap(),
            JsValue::Boolean(true)
        );
    }

    #[test]
    fn next_timer_deadline_is_exposed_and_cancellation_removes_it() {
        let mut browser = KatzEngine.new_dom_runtime().unwrap();

        browser
            .evaluate("window.pendingTimer = setTimeout(function() {}, 60000);")
            .unwrap();

        assert!(browser.next_timer_deadline().is_some());

        browser
            .evaluate("clearTimeout(window.pendingTimer);")
            .unwrap();

        assert!(browser.next_timer_deadline().is_none());
    }
}

#[cfg(test)]
mod dom_prototype_tests {
    use super::{JsValue, KatzEngine};

    #[test]
    fn dom_interfaces_expose_expected_prototype_chains() {
        let mut browser = KatzEngine.new_dom_runtime().unwrap();

        let result = browser
            .evaluate(
                r#"
                let div = document.createElement("div");
                let imageNode = document.createElement("img");
                let image = new Image(40, 20);
                let svg = document.createElementNS(
                    "http://www.w3.org/2000/svg",
                    "svg"
                );
                let text = document.createTextNode("hello");
                let comment = document.createComment("note");
                let fragment = document.createDocumentFragment();
                let event = new Event("prototype-test");
                let legacyEvent = document.createEvent("Event");

                document instanceof Node
                    && document instanceof Document
                    && div instanceof Node
                    && div instanceof Element
                    && div instanceof HTMLElement
                    && !(div instanceof HTMLImageElement)
                    && !(div instanceof Image)
                    && imageNode instanceof Node
                    && imageNode instanceof Element
                    && imageNode instanceof HTMLElement
                    && imageNode instanceof HTMLImageElement
                    && imageNode instanceof Image
                    && image instanceof Image
                    && image instanceof HTMLImageElement
                    && image instanceof HTMLElement
                    && image instanceof Element
                    && image instanceof Node
                    && svg instanceof Node
                    && svg instanceof Element
                    && svg instanceof SVGElement
                    && !(svg instanceof HTMLElement)
                    && fragment instanceof Node
                    && fragment instanceof DocumentFragment
                    && text instanceof Node
                    && text instanceof CharacterData
                    && text instanceof Text
                    && comment instanceof Node
                    && comment instanceof CharacterData
                    && comment instanceof Comment
                    && event instanceof Event
                    && legacyEvent instanceof Event
                    && Node.prototype.isPrototypeOf(div)
                    && Element.prototype.isPrototypeOf(div)
                    && HTMLElement.prototype.isPrototypeOf(div)
                    && Image.prototype.isPrototypeOf(imageNode)
                    && HTMLImageElement.prototype.isPrototypeOf(imageNode)
                    && HTMLImageElement.prototype.isPrototypeOf(image)
                    && Event.prototype.isPrototypeOf(event)
                    && Event.prototype.isPrototypeOf(legacyEvent)
                    && window.Node === Node
                    && window.Element === Element
                    && window.HTMLElement === HTMLElement
                    && window.HTMLImageElement === HTMLImageElement
                    && window.Image === Image
                    && window.Event === Event
                    && window.EventTarget === EventTarget
                    && window.Document === Document
                    && window.DocumentFragment === DocumentFragment
                    && window.DocumentType === DocumentType
                    && window.CharacterData === CharacterData
                    && window.Text === Text
                    && window.Comment === Comment
                    && window.CDATASection === CDATASection
                    && window.ProcessingInstruction === ProcessingInstruction
                    && window.SVGElement === SVGElement
                    && window.Window === Window
                    && Node.prototype.isPrototypeOf(document)
                    && EventTarget.prototype.isPrototypeOf(document)
                    && CharacterData.prototype.isPrototypeOf(text)
                    && SVGElement.prototype.isPrototypeOf(svg)
                    && image.width === 40
                    && image.height === 20;
                "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::Boolean(true));
    }
}

#[cfg(test)]
mod dom_node_expando_property_tests {
    use super::*;

    #[test]
    fn non_image_dimensions_are_expandos_and_image_dimensions_remain_attributes() {
        let engine = KatzEngine::new();
        let mut runtime = engine.new_dom_runtime().unwrap();

        let result = runtime
            .evaluate(
                r#"
                let div = document.createElement("div");
                div.height = 240;
                div.width = 320;

                let image = document.createElement("img");
                image.height = 80;
                image.width = 120;

                div.height === 240
                    && div.width === 320
                    && div.getAttribute("height") === null
                    && div.getAttribute("width") === null
                    && image.height === 80
                    && image.width === 120
                    && image.getAttribute("height") === "80"
                    && image.getAttribute("width") === "120";
                "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::Boolean(true));
    }

    #[test]
    fn expandos_support_undefined_values_enumeration_and_deletion() {
        let engine = KatzEngine::new();
        let mut runtime = engine.new_dom_runtime().unwrap();

        let result = runtime
            .evaluate(
                r#"
                let element = document.createElement("div");
                element.height = 240;
                element.optionalValue = undefined;

                let keys = Object.keys(element);
                let names = Object.getOwnPropertyNames(element);
                let descriptor = Object.getOwnPropertyDescriptor(element, "height");

                let beforeDelete =
                    element.hasOwnProperty("height")
                    && ("optionalValue" in element)
                    && element.optionalValue === undefined
                    && keys.indexOf("height") >= 0
                    && keys.indexOf("optionalValue") >= 0
                    && names.indexOf("height") >= 0
                    && descriptor.value === 240
                    && descriptor.enumerable === true;

                let deleted = delete element.height;
                beforeDelete
                    && deleted
                    && !element.hasOwnProperty("height")
                    && !("height" in element)
                    && Object.keys(element).indexOf("height") < 0;
                "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::Boolean(true));
    }

    #[test]
    fn expando_data_descriptors_preserve_enumerability() {
        let engine = KatzEngine::new();
        let mut runtime = engine.new_dom_runtime().unwrap();

        let result = runtime
            .evaluate(
                r#"
                let element = document.createElement("div");
                Object.defineProperty(element, "hiddenValue", {
                    value: 41,
                    writable: true,
                    enumerable: false,
                    configurable: true
                });

                let descriptor =
                    Object.getOwnPropertyDescriptor(element, "hiddenValue");

                element.hiddenValue === 41
                    && element.hasOwnProperty("hiddenValue")
                    && descriptor.value === 41
                    && descriptor.enumerable === false
                    && Object.keys(element).indexOf("hiddenValue") < 0
                    && Object.getOwnPropertyNames(element).indexOf("hiddenValue") >= 0;
                "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::Boolean(true));
    }

    #[test]
    fn expando_accessors_use_the_dom_node_as_receiver() {
        let engine = KatzEngine::new();
        let mut runtime = engine.new_dom_runtime().unwrap();

        let result = runtime
            .evaluate(
                r#"
                let element = document.createElement("div");
                let stored = 3;

                Object.defineProperty(element, "measured", {
                    get: function() { return stored; },
                    set: function(next) { stored = next; },
                    enumerable: true,
                    configurable: true
                });

                element.measured = 27;

                element.measured === 27
                    && Object.keys(element).indexOf("measured") >= 0
                    && Object.getOwnPropertyDescriptor(element, "measured").enumerable;
                "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::Boolean(true));
    }
}

#[cfg(test)]
mod canvas_2d_tests {
    use super::*;

    #[test]
    fn canvas_context_is_persistent_and_rasterizes_basic_rectangles() {
        let engine = KatzEngine::new();
        let mut runtime = engine.new_dom_runtime().unwrap();

        let result = runtime
            .evaluate(
                r##"
                var canvas = document.createElement("canvas");
                canvas.width = 3;
                canvas.height = 2;

                var context = canvas.getContext("2d");
                context.fillStyle = "#ff0000";
                context.fillRect(0, 0, 1, 1);

                context.fillStyle = "rgba(0, 0, 255, 0.5)";
                context.fillRect(1, 0, 1, 1);

                context.fillStyle = "#00ff00";
                context.fillRect(2, 0, 1, 1);
                context.clearRect(2, 0, 1, 1);

                context.canvas === canvas
                    && canvas.getContext("2d") === context
                    && canvas.getContext("webgl") === null
                    && canvas.width === 3
                    && canvas.height === 2;
                "##,
            )
            .unwrap();

        assert_eq!(result, JsValue::Boolean(true));

        let snapshots = runtime.canvas_surfaces_for_render();
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].1, 3);
        assert_eq!(snapshots[0].2, 2);
        assert_eq!(&snapshots[0].3[0..4], &[255, 0, 0, 255]);
        assert_eq!(&snapshots[0].3[4..8], &[0, 0, 255, 128]);
        assert_eq!(&snapshots[0].3[8..12], &[0, 0, 0, 0]);
    }

    #[test]
    fn changing_canvas_dimensions_resets_pixels_and_context_state() {
        let engine = KatzEngine::new();
        let mut runtime = engine.new_dom_runtime().unwrap();

        let result = runtime
            .evaluate(
                r##"
                var canvas = document.createElement("canvas");
                var context = canvas.getContext("2d");
                context.fillStyle = "#ff0000";
                context.fillRect(0, 0, 1, 1);

                canvas.width = 4;
                context === canvas.getContext("2d")
                    && canvas.width === 4
                    && context.fillStyle === "#000000";
                "##,
            )
            .unwrap();

        assert_eq!(result, JsValue::Boolean(true));

        let snapshots = runtime.canvas_surfaces_for_render();
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].1, 4);
        assert_eq!(snapshots[0].2, 150);
        assert!(snapshots[0].3.iter().all(|byte| *byte == 0));
    }
}

#[cfg(test)]
mod image_constructor_tests {
    use super::*;

    #[test]
    fn image_constructor_creates_dom_image_with_properties() {
        let engine = KatzEngine::new();
        let mut runtime = engine.new_dom_runtime().unwrap();

        let result = runtime.evaluate(
            "let image = new Image(120, 80);              image.src = '/pixel.png';              image.tagName === 'IMG' && image.width === 120 &&              image.height === 80 && image.src === '/pixel.png' &&              image.getAttribute('src') === '/pixel.png' && window.Image === Image;"
        ).unwrap();

        assert_eq!(result, JsValue::Boolean(true));
        let candidates = runtime.image_resource_candidates().unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].1, "/pixel.png");
    }

    #[test]
    fn image_constructor_requires_new() {
        let engine = KatzEngine::new();
        let mut runtime = engine.new_dom_runtime().unwrap();
        assert!(matches!(
            runtime.evaluate("Image();"),
            Err(JsError::Type(_))
        ));
    }

    #[test]
    fn detached_images_are_discovered_while_javascript_reference_is_live() {
        let engine = KatzEngine::new();
        let mut runtime = engine.new_dom_runtime().unwrap();

        runtime.evaluate(
            "let detached = new window.Image();              detached.crossOrigin = 'anonymous';              detached.src = 'https://example.test/image.png';"
        ).unwrap();

        let candidates = runtime.image_resource_candidates().unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].1, "https://example.test/image.png");
        assert_eq!(candidates[0].2.as_deref(), Some("anonymous"));
    }
}

#[cfg(test)]
mod window_event_target_tests {
    use super::{JsValue, KatzEngine};

    #[test]
    fn window_event_constructor_and_dispatch_use_the_dom_event_registry() {
        let engine = KatzEngine::new();
        let mut browser = engine.new_dom_runtime().unwrap();

        let result = browser
            .evaluate(
                r#"
                let observed = "";
                window.addEventListener("katz-window-test", function(event) {
                    observed = event.type + ":" + event.bubbles + ":" + event.cancelable;
                    event.preventDefault();
                });

                let event = new Event("katz-window-test", {
                    bubbles: true,
                    cancelable: true
                });
                let dispatchResult = window.dispatchEvent(event);

                dispatchResult === false
                    && observed === "katz-window-test:true:true"
                    && event.defaultPrevented === true
                    && event.target !== null;
                "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::Boolean(true));
    }

    #[test]
    fn window_remove_event_listener_removes_the_registered_callback() {
        let engine = KatzEngine::new();
        let mut browser = engine.new_dom_runtime().unwrap();

        let result = browser
            .evaluate(
                r#"
                let calls = 0;
                let listener = function(event) {
                    calls++;
                };

                window.addEventListener("katz-remove-test", listener);
                window.removeEventListener("katz-remove-test", listener);

                let event = new Event("katz-remove-test");
                let dispatchResult = window.dispatchEvent(event);

                calls === 0 && dispatchResult === true;
                "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::Boolean(true));
    }

    #[test]
    fn window_inherits_callable_event_target_prototype_methods() {
        let engine = KatzEngine::new();
        let mut browser = engine.new_dom_runtime().unwrap();

        let result = browser
            .evaluate(
                r#"
                var add = Object.getOwnPropertyDescriptor(
                    EventTarget.prototype, "addEventListener"
                );
                var remove = Object.getOwnPropertyDescriptor(
                    EventTarget.prototype, "removeEventListener"
                );
                var dispatch = Object.getOwnPropertyDescriptor(
                    EventTarget.prototype, "dispatchEvent"
                );

                Object.defineProperty(
                    EventTarget.prototype,
                    "__shady_native_addEventListener",
                    add
                );
                Object.defineProperty(
                    EventTarget.prototype,
                    "__shady_native_removeEventListener",
                    remove
                );
                Object.defineProperty(
                    EventTarget.prototype,
                    "__shady_native_dispatchEvent",
                    dispatch
                );

                var calls = 0;
                var listener = function() { calls++; };

                window.__shady_native_addEventListener.call(
                    window, "prototype-event-test", listener
                );

                var dispatched = window.__shady_native_dispatchEvent.call(
                    window, new Event("prototype-event-test")
                );

                window.__shady_native_removeEventListener.call(
                    window, "prototype-event-test", listener
                );

                typeof window.__shady_native_addEventListener === "function"
                    && typeof window.__shady_native_removeEventListener === "function"
                    && typeof window.__shady_native_dispatchEvent === "function"
                    && Window.prototype.isPrototypeOf(window)
                    && EventTarget.prototype.isPrototypeOf(window)
                    && dispatched === true
                    && calls === 1;
                "#,
            )
            .unwrap();

        assert_eq!(result, JsValue::Boolean(true));
    }

    #[test]
    fn window_event_constructor_is_the_global_event_constructor() {
        let engine = KatzEngine::new();
        let mut browser = engine.new_dom_runtime().unwrap();

        let result = browser.evaluate("window.Event === Event").unwrap();

        assert_eq!(result, JsValue::Boolean(true));
    }
}

#[cfg(test)]
mod dom_exception_tests {
    use super::*;

    #[test]
    fn dom_exception_exposes_fields_and_inherits_from_error() {
        let engine = KatzEngine::new();
        let mut runtime = engine.new_dom_runtime().unwrap();

        let result = runtime
            .evaluate(
                "let exception = new DOMException('fetch failed', 'NetworkError'); \
             exception.name === 'NetworkError' && \
             exception.message === 'fetch failed' && \
             exception.code === 19 && \
             exception instanceof DOMException && \
             exception instanceof Error && \
             DOMException.prototype.isPrototypeOf(exception) && \
             window.DOMException === DOMException",
            )
            .unwrap();

        assert_eq!(result, JsValue::Boolean(true));
    }

    #[test]
    fn dom_exception_constructor_requires_new() {
        let engine = KatzEngine::new();
        let mut runtime = engine.new_dom_runtime().unwrap();

        assert!(matches!(
            runtime.evaluate("DOMException('message', 'NetworkError')"),
            Err(JsError::Type(_))
        ));
    }
}

#[cfg(test)]
mod dom_message_channel_tests {
    use super::*;

    #[test]
    fn message_channel_constructor_exposes_two_distinct_ports() {
        let mut browser = KatzEngine.new_dom_runtime().unwrap();

        let value = browser
            .evaluate(
                "typeof MessageChannel === 'function' && \
                 window.MessageChannel === MessageChannel && \
                 (function() { \
                     var channel = new MessageChannel(); \
                     return channel instanceof MessageChannel && \
                         channel.port1 !== channel.port2 && \
                         typeof channel.port1.postMessage === 'function' && \
                         typeof channel.port2.start === 'function' && \
                         typeof channel.port2.close === 'function'; \
                 })()",
            )
            .unwrap();

        assert_eq!(value, JsValue::Boolean(true));
    }

    #[test]
    fn post_message_dispatches_asynchronously_with_message_event_fields() {
        let mut browser = KatzEngine.new_dom_runtime().unwrap();

        browser
            .evaluate(
                "window.messageChannel = new MessageChannel(); \
                 window.messageReceived = 'not-yet'; \
                 window.messageTargetMatches = false; \
                 window.messageEventType = ''; \
                 window.messageChannel.port2.onmessage = function(event) { \
                     window.messageReceived = event.data; \
                     window.messageTargetMatches = \
                         event.target === window.messageChannel.port2; \
                     window.messageEventType = event.type; \
                 }; \
                 window.messageChannel.port1.postMessage('hello');",
            )
            .unwrap();

        assert_eq!(
            browser.evaluate("window.messageReceived").unwrap(),
            JsValue::String("not-yet".into())
        );
        assert!(browser.next_timer_deadline().is_some());

        let report = browser.process_due_timers();
        assert_eq!(report.executed, 1);
        assert!(report.errors.is_empty());

        let delivered = browser
            .evaluate(
                "window.messageReceived === 'hello' && \
                 window.messageTargetMatches && \
                 window.messageEventType === 'message'",
            )
            .unwrap();

        assert_eq!(delivered, JsValue::Boolean(true));
    }

    #[test]
    fn messages_wait_until_the_receiving_port_is_started() {
        let mut browser = KatzEngine.new_dom_runtime().unwrap();

        browser
            .evaluate(
                "window.messageChannel = new MessageChannel(); \
                 window.queuedMessage = ''; \
                 window.messageChannel.port1.postMessage('queued');",
            )
            .unwrap();

        assert!(browser.next_timer_deadline().is_none());

        browser
            .evaluate(
                "window.messageChannel.port2.onmessage = function(event) { \
                     window.queuedMessage = event.data; \
                 };",
            )
            .unwrap();

        assert!(browser.next_timer_deadline().is_some());

        let report = browser.process_due_timers();
        assert_eq!(report.executed, 1);
        assert!(report.errors.is_empty());

        assert_eq!(
            browser.evaluate("window.queuedMessage").unwrap(),
            JsValue::String("queued".into())
        );
    }

    #[test]
    fn message_event_listeners_receive_fifo_messages() {
        let mut browser = KatzEngine.new_dom_runtime().unwrap();

        browser
            .evaluate(
                "window.messageChannel = new MessageChannel(); \
                 window.messageSequence = ''; \
                 window.messageChannel.port2.addEventListener( \
                     'message', function(event) { \
                         window.messageSequence += event.data; \
                     } \
                 ); \
                 window.messageChannel.port2.start(); \
                 window.messageChannel.port1.postMessage('a'); \
                 window.messageChannel.port1.postMessage('b');",
            )
            .unwrap();

        let first_turn = browser.process_due_timers();
        assert_eq!(first_turn.executed, 1);
        assert!(first_turn.errors.is_empty());

        let second_turn = browser.process_due_timers();
        assert_eq!(second_turn.executed, 1);
        assert!(second_turn.errors.is_empty());

        assert_eq!(
            browser.evaluate("window.messageSequence").unwrap(),
            JsValue::String("ab".into())
        );
    }

    #[test]
    fn closed_message_ports_discard_pending_and_future_messages() {
        let mut browser = KatzEngine.new_dom_runtime().unwrap();

        browser
            .evaluate(
                "window.messageChannel = new MessageChannel(); \
                 window.messageReceived = false; \
                 window.messageChannel.port2.onmessage = function() { \
                     window.messageReceived = true; \
                 }; \
                 window.messageChannel.port2.close(); \
                 window.messageChannel.port1.postMessage('ignored');",
            )
            .unwrap();

        assert!(browser.next_timer_deadline().is_none());

        let report = browser.process_due_timers();
        assert_eq!(report.executed, 0);
        assert!(report.errors.is_empty());

        assert_eq!(
            browser.evaluate("window.messageReceived").unwrap(),
            JsValue::Boolean(false)
        );
    }

    #[test]
    fn remove_event_listener_prevents_queued_message_callback() {
        let mut browser = KatzEngine.new_dom_runtime().unwrap();

        browser
            .evaluate(
                "window.messageChannel = new MessageChannel(); \
                 window.messageListenerCalls = 0; \
                 window.messageListener = function() { \
                     window.messageListenerCalls++; \
                 }; \
                 window.messageChannel.port2.addEventListener( \
                     'message', window.messageListener \
                 ); \
                 window.messageChannel.port2.removeEventListener( \
                     'message', window.messageListener \
                 ); \
                 window.messageChannel.port1.postMessage('ignored');",
            )
            .unwrap();

        let report = browser.process_due_timers();
        assert_eq!(report.executed, 1);
        assert!(report.errors.is_empty());

        assert_eq!(
            browser.evaluate("window.messageListenerCalls").unwrap(),
            JsValue::Number(0.0)
        );
    }
}

#[cfg(test)]
mod script_source_diagnostic_tests {
    use super::{
        MAX_SCRIPT_SOURCE_DIAGNOSTIC_EXCERPT_CHARS, MAX_SCRIPT_SOURCE_DIAGNOSTICS,
        record_script_source_diagnostic,
    };

    #[test]
    fn source_diagnostic_excerpt_is_uniformly_bounded() {
        let source = "🦊".repeat(MAX_SCRIPT_SOURCE_DIAGNOSTIC_EXCERPT_CHARS + 1);
        let mut diagnostics = Vec::new();

        record_script_source_diagnostic(&mut diagnostics, 1, &source);

        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].source_length_bytes, source.len());
        assert_eq!(
            diagnostics[0].excerpt.chars().count(),
            MAX_SCRIPT_SOURCE_DIAGNOSTIC_EXCERPT_CHARS
        );
        assert!(diagnostics[0].truncated);
    }

    #[test]
    fn source_diagnostic_collection_has_a_fixed_limit() {
        let mut diagnostics = Vec::new();

        for script_index in 1..=MAX_SCRIPT_SOURCE_DIAGNOSTICS + 1 {
            record_script_source_diagnostic(
                &mut diagnostics,
                script_index,
                "throw new Error('test');",
            );
        }

        assert_eq!(diagnostics.len(), MAX_SCRIPT_SOURCE_DIAGNOSTICS);
        assert_eq!(
            diagnostics.last().map(|diagnostic| diagnostic.script_index),
            Some(MAX_SCRIPT_SOURCE_DIAGNOSTICS)
        );
    }
}
