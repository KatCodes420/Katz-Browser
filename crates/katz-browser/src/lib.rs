//! Host-facing browser session built on Katz's HTML, DOM, JavaScript,
//! and HTTP resource-loading components.
//!
//! Each session owns one network loader and therefore one cookie context.
//! Navigation supports UTF-8 HTML documents over HTTP and HTTPS. The host
//! application must call `process_async_script_completions` from the runtime
//! owner thread when it wants completed async scripts to execute.

use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet, VecDeque},
    fmt,
    rc::Rc,
    sync::{
        Arc,
        mpsc::{self, Receiver, Sender, TryRecvError},
    },
    time::{Duration, Instant},
};

pub use katz_core::{KeyboardEventData, MouseEventData};

use encoding_rs::Encoding;
use katz_core::{
    ComputedStyleResolver, JsError, JsValue, KatzDomRuntime, KatzEngine, ScriptExecutionReport,
    ScriptResourceCredentialsMode, ScriptResourceError, ScriptResourceFetchOptions,
    ScriptResourceLoader, ScriptResourceRequest, ScriptResourceRequestMode, ScriptResourceResponse,
    TimerExecutionReport,
};
use katz_css::{
    ComputedStyles, FontDisplay, MediaContext,
    compute_styles_with_external_stylesheets_and_media_and_bases, media_query_matches,
};
use katz_dom::{Document, ElementNamespace, NodeId, NodeKind};
use katz_image::ImageBitmap;
use katz_layout::{
    FontFace, LayoutOptions, LayoutTree, LoadedFontFace, font_face_match_rank,
    font_face_unicode_range_matches_any, layout_document_with_fonts_and_image_sizes,
    parse_font_family_list,
};
use katz_net::{BinaryResourceFetchResponse, BrowserResourceLoader, KatzNetworkLoader};
use url::Url;

mod ipc_resource_loader;
pub use ipc_resource_loader::IpcResourceLoader;

/// Maximum size of a downloaded WebM media resource (64 MiB).
pub const MAX_MEDIA_RESOURCE_BYTES: usize = 64 * 1024 * 1024;

/// Initially permit one in-flight media download per browser session.
const MAX_PENDING_MEDIA_REQUESTS: usize = 1;

/// Errors produced while navigating or operating a browser session.
#[derive(Debug)]
pub enum BrowserError {
    InvalidUrl(String),
    UnsupportedScheme(String),
    Network(ScriptResourceError),
    UnsupportedContentType(String),
    UnsupportedEncoding(String),
    MissingFinalUrl,
    JavaScript(JsError),
    NoDocument,
}

impl fmt::Display for BrowserError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUrl(error) => write!(formatter, "Invalid navigation URL: {error}"),
            Self::UnsupportedScheme(scheme) => {
                write!(formatter, "Unsupported navigation scheme: {scheme}")
            }
            Self::Network(error) => write!(formatter, "Navigation network error: {error:?}"),
            Self::UnsupportedContentType(content_type) => {
                write!(
                    formatter,
                    "Unsupported document Content-Type: {content_type}"
                )
            }
            Self::UnsupportedEncoding(encoding) => {
                write!(
                    formatter,
                    "Unsupported document character encoding: {encoding}"
                )
            }
            Self::MissingFinalUrl => {
                formatter.write_str("The document response did not contain a final URL")
            }
            Self::JavaScript(error) => write!(formatter, "JavaScript runtime error: {error:?}"),
            Self::NoDocument => formatter.write_str("The browser session has no loaded document"),
        }
    }
}

impl std::error::Error for BrowserError {}

impl From<ScriptResourceError> for BrowserError {
    fn from(error: ScriptResourceError) -> Self {
        Self::Network(error)
    }
}

impl From<JsError> for BrowserError {
    fn from(error: JsError) -> Self {
        Self::JavaScript(error)
    }
}

/// Summary of a completed top-level navigation.
#[derive(Debug)]
pub struct NavigationReport {
    /// URL supplied to `navigate`.
    pub requested_url: String,
    /// Final document URL after redirects.
    pub final_url: String,
    /// Scripts encountered and executed while parsing this document.
    pub scripts: ScriptExecutionReport,
}

/// Summary of external stylesheet loading performed for a document.
/// Summary of CSS font resources discovered and loaded for a document.
#[derive(Clone, Debug, Default)]
pub struct FontLoadReport {
    pub discovered: usize,
    /// Faces available to layout, including faces reused from the cache.
    pub loaded: usize,
    /// Successfully reused parsed font resources from this session's cache.
    pub cache_hits: usize,
    /// Font faces whose network requests have not completed yet.
    pub pending: usize,
    /// Font-face declarations not needed by visible text in this layout.
    pub unused: usize,
    pub skipped: usize,
    pub errors: Vec<String>,
    /// Current loading state for each processed @font-face declaration.
    pub statuses: Vec<FontFaceLoadStatus>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FontFaceLoadState {
    Loaded,
    Pending(FontDisplayPhase),
    /// The face's font-display swap period expired; keep using the fallback.
    Expired,
    /// No visible text currently requires this face.
    Unused,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FontFaceLoadStatus {
    pub family: String,
    pub state: FontFaceLoadState,
}

/// Results consumed by the browser thread from completed font requests.
#[derive(Debug, Default)]
pub struct FontCompletionReport {
    pub completed: usize,
    pub loaded: usize,
    pub failed: usize,
    pub errors: Vec<String>,
    /// True when a newly loaded active-page font produced a replacement layout.
    pub reflowed: bool,
    /// Errors encountered while rebuilding the last layout.
    pub reflow_errors: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct StylesheetLoadReport {
    pub discovered: usize,
    pub loaded: usize,
    pub skipped: usize,
    pub errors: Vec<String>,
    /// Font resource results produced during layout.
    pub fonts: FontLoadReport,
}

/// A layout and the exact computed styles used to produce it.
#[derive(Debug)]
pub struct StyledLayout {
    pub layout: LayoutTree,
    pub styles: ComputedStyles,
    pub report: StylesheetLoadReport,
}

/// A replacement layout generated after an asynchronous font becomes usable.
#[derive(Debug)]
pub struct ReflowedLayout {
    /// Updated geometry, text fragments, and document height.
    pub layout: LayoutTree,
    /// Computed styles used for the replacement layout.
    pub styles: ComputedStyles,
    /// Stylesheet and font loading report associated with this layout.
    pub report: StylesheetLoadReport,
}

/// Summary of asynchronous image resource processing.
#[derive(Debug, Default)]
pub struct ImageCompletionReport {
    pub completed: usize,
    pub loaded: usize,
    pub failed: usize,
    pub reflowed: bool,
    pub errors: Vec<String>,
}

/// Maximum response body size accepted for one external stylesheet.
const MAX_STYLESHEET_BYTES: usize = 2 * 1024 * 1024;
/// Maximum response body size accepted for one font.
const MAX_FONT_BYTES: usize = 8 * 1024 * 1024;
/// Maximum total font data downloaded or decoded for one page.
const MAX_TOTAL_FONT_BYTES: usize = 32 * 1024 * 1024;
/// Bound in-flight font responses to four independently limited 8 MiB bodies.
const MAX_PENDING_FONT_REQUESTS: usize = 4;

fn font_page_total(current: usize, additional: usize) -> Option<usize> {
    let total = current.checked_add(additional)?;
    (total <= MAX_TOTAL_FONT_BYTES).then_some(total)
}
/// Maximum number of @font-face declarations processed per layout operation.
const MAX_FONT_FACES: usize = 64;
/// Bound distinct visible codepoints considered during font discovery.
const MAX_FONT_DISCOVERY_CHARACTERS: usize = 65_536;

/// The active phase of an unloaded web font's display timeline.
///
/// This describes the CSS policy. The current layout engine does not paint
/// text, so a host renderer must apply the invisible/visible behavior.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FontDisplayPhase {
    /// The fallback font is in the temporary block period.
    Block,
    /// The fallback font is visible and a late web font may replace it.
    Swap,
    /// The swap period expired; keep using the fallback.
    Failure,
}

/// Resolve Katz's current user-agent font-display policy at an elapsed time.
///
/// Katz currently maps `auto` to a 3-second block period followed by an
/// unlimited swap period. CSS permits user agents to choose this behavior.
/// Timers currently begin when a font resource is scheduled. Since Katz
/// eagerly scans @font-face rules, this is not yet first-use timing.
pub fn font_display_phase(display: FontDisplay, elapsed: Duration) -> FontDisplayPhase {
    let (block_period, swap_period) = match display {
        FontDisplay::Auto | FontDisplay::Block => (Duration::from_secs(3), None),
        FontDisplay::Swap => (Duration::from_millis(100), None),
        FontDisplay::Fallback => (Duration::from_millis(100), Some(Duration::from_secs(3))),
        FontDisplay::Optional => (Duration::from_millis(100), Some(Duration::ZERO)),
    };

    if elapsed < block_period {
        return FontDisplayPhase::Block;
    }

    match swap_period {
        None => FontDisplayPhase::Swap,
        Some(period) if elapsed.saturating_sub(block_period) < period => FontDisplayPhase::Swap,
        Some(_) => FontDisplayPhase::Failure,
    }
}

/// Maximum memory retained by the session's parsed-font cache.
const MAX_CACHED_FONT_BYTES: usize = 32 * 1024 * 1024;
/// Maximum number of distinct font resources retained by one session.
const MAX_CACHED_FONT_ENTRIES: usize = 64;

type FontCacheKey = (String, String);
type PendingFontKey = (u64, FontCacheKey);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct FontDisplayUsageKey {
    generation: u64,
    resource: FontCacheKey,
    family: String,
    weight: String,
    style: String,
    unicode_range: String,
    font_display: FontDisplay,
}

struct PendingFontResource {
    reserved_bytes: usize,
    /// Each face gets its own timer, beginning at its first visible-text use.
    usages: HashMap<FontDisplayUsageKey, Instant>,
}

fn expired_font_display_usages(pending: &PendingFontResource) -> Vec<FontDisplayUsageKey> {
    pending
        .usages
        .iter()
        .filter(|&(usage, started_at)| {
            font_display_phase(usage.font_display, started_at.elapsed())
                == FontDisplayPhase::Failure
        })
        .map(|(usage, _)| usage.clone())
        .collect()
}

struct FontResourceCompletion {
    generation: u64,
    key: FontCacheKey,
    result: Result<BinaryResourceFetchResponse, ScriptResourceError>,
}

struct ImageResourceCompletion {
    generation: u64,
    key: ImageCacheKey,
    reserved_bytes: usize,
    result: Result<BinaryResourceFetchResponse, ScriptResourceError>,
}

/// A successfully fetched WebM media resource.
#[derive(Debug)]
pub struct MediaResource {
    /// Identifier returned by request_media_resource().
    pub request_id: u64,
    /// Final resource URL after redirects.
    pub final_url: String,
    /// Response Content-Type.
    pub content_type: String,
    /// Owned response bytes, ready to transfer to a decoder.
    pub body: Vec<u8>,
}

/// Results drained from the asynchronous media-resource queue.
#[derive(Debug, Default)]
pub struct MediaResourceCompletionReport {
    pub completed: usize,
    pub failed: usize,
    pub stale: usize,
    pub resources: Vec<MediaResource>,
    pub errors: Vec<String>,
}

struct MediaResourceCompletion {
    generation: u64,
    request_id: u64,
    result: Result<BinaryResourceFetchResponse, ScriptResourceError>,
}

#[derive(Default)]
struct FontPageBudget {
    generation: u64,
    downloaded_bytes: usize,
    reserved_download_bytes: usize,
    decoded_bytes: usize,
    decoded_resources: HashSet<FontCacheKey>,
}

impl FontPageBudget {
    /// Reserve the maximum response allowance before submitting a request.
    /// The final reservation may be smaller than MAX_FONT_BYTES when the
    /// page has less remaining download capacity.
    fn reserve_download(&mut self) -> Option<usize> {
        let consumed = font_page_total(self.downloaded_bytes, self.reserved_download_bytes)?;
        let available = MAX_TOTAL_FONT_BYTES.checked_sub(consumed)?;

        if available == 0 {
            return None;
        }

        let reservation = available.min(MAX_FONT_BYTES);
        self.reserved_download_bytes = self.reserved_download_bytes.checked_add(reservation)?;
        Some(reservation)
    }

    /// Convert a reservation into the actual bytes received.
    fn settle_download(
        &mut self,
        reserved_bytes: usize,
        received_bytes: usize,
    ) -> Result<(), String> {
        if reserved_bytes > self.reserved_download_bytes || received_bytes > reserved_bytes {
            return Err("font download exceeded its reserved page budget".to_owned());
        }

        self.reserved_download_bytes -= reserved_bytes;

        let next_total = font_page_total(self.downloaded_bytes, received_bytes)
            .ok_or_else(|| "total downloaded font data exceeded the page limit".to_owned())?;

        self.downloaded_bytes = next_total;
        Ok(())
    }

    fn cancel_download(&mut self, reserved_bytes: usize) {
        self.reserved_download_bytes = self.reserved_download_bytes.saturating_sub(reserved_bytes);
    }
}

struct CachedFont {
    face: FontFace,
    byte_count: usize,
}

#[derive(Default)]
struct FontCache {
    entries: HashMap<FontCacheKey, CachedFont>,
    // Least recently used at the front, most recently used at the back.
    recency: VecDeque<FontCacheKey>,
    total_bytes: usize,
}

impl FontCache {
    fn get(&mut self, key: &FontCacheKey) -> Option<(FontFace, usize)> {
        let cached = self.entries.get(key)?;
        let result = (cached.face.clone(), cached.byte_count);

        self.recency.retain(|candidate| candidate != key);
        self.recency.push_back(key.clone());

        Some(result)
    }

    fn insert(&mut self, key: FontCacheKey, face: FontFace, byte_count: usize) {
        if byte_count > MAX_CACHED_FONT_BYTES || MAX_CACHED_FONT_ENTRIES == 0 {
            return;
        }

        if let Some(previous) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(previous.byte_count);
        }
        self.recency.retain(|candidate| candidate != &key);

        while self.entries.len() >= MAX_CACHED_FONT_ENTRIES
            || self.total_bytes.saturating_add(byte_count) > MAX_CACHED_FONT_BYTES
        {
            let Some(oldest) = self.recency.pop_front() else {
                break;
            };

            if let Some(removed) = self.entries.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.byte_count);
            }
        }

        if self.entries.len() >= MAX_CACHED_FONT_ENTRIES
            || self.total_bytes.saturating_add(byte_count) > MAX_CACHED_FONT_BYTES
        {
            return;
        }

        self.total_bytes += byte_count;
        self.entries
            .insert(key.clone(), CachedFont { face, byte_count });
        self.recency.push_back(key);
    }
}

/// Maximum decoded image memory retained by one browser session.
const MAX_CACHED_IMAGE_BYTES: usize = 64 * 1024 * 1024;
/// Maximum number of distinct decoded images retained by one session.
const MAX_CACHED_IMAGE_ENTRIES: usize = 64;

/// Maximum total image response data downloaded for one page.
const MAX_TOTAL_IMAGE_DOWNLOAD_BYTES: usize = 64 * 1024 * 1024;
/// Maximum total decoded RGBA image data charged to one page.
const MAX_TOTAL_DECODED_IMAGE_BYTES: usize = 64 * 1024 * 1024;
/// Limit concurrently pending image responses.
const MAX_PENDING_IMAGE_REQUESTS: usize = 4;
/// Limit distinct image resources requested by one page.
const MAX_IMAGES_PER_PAGE: usize = 64;
/// Each encoded response is independently limited by the decoder's input bound.
const MAX_IMAGE_RESPONSE_BYTES: usize = katz_image::MAX_ENCODED_IMAGE_BYTES;

type ImageCacheKey = (
    String,
    String,
    ScriptResourceRequestMode,
    ScriptResourceCredentialsMode,
);

fn image_cache_key(
    origin: String,
    url: String,
    options: ScriptResourceFetchOptions,
) -> ImageCacheKey {
    (origin, url, options.mode, options.credentials_mode)
}
type PendingImageKey = (u64, ImageCacheKey);

struct CachedImage {
    bitmap: Arc<ImageBitmap>,
    byte_count: usize,
}

#[derive(Default)]
struct ImageCache {
    entries: HashMap<ImageCacheKey, CachedImage>,
    // Least recently used at the front, most recently used at the back.
    recency: VecDeque<ImageCacheKey>,
    total_bytes: usize,
}

impl ImageCache {
    fn get(&mut self, key: &ImageCacheKey) -> Option<Arc<ImageBitmap>> {
        let bitmap = self.entries.get(key)?.bitmap.clone();

        self.recency.retain(|candidate| candidate != key);
        self.recency.push_back(key.clone());

        Some(bitmap)
    }

    fn insert(&mut self, key: ImageCacheKey, bitmap: Arc<ImageBitmap>) {
        let byte_count = bitmap.rgba_bytes().len();

        if byte_count > MAX_CACHED_IMAGE_BYTES || MAX_CACHED_IMAGE_ENTRIES == 0 {
            return;
        }

        if let Some(previous) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(previous.byte_count);
        }
        self.recency.retain(|candidate| candidate != &key);

        while self.entries.len() >= MAX_CACHED_IMAGE_ENTRIES
            || self.total_bytes.saturating_add(byte_count) > MAX_CACHED_IMAGE_BYTES
        {
            let Some(oldest) = self.recency.pop_front() else {
                break;
            };

            if let Some(removed) = self.entries.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.byte_count);
            }
        }

        if self.entries.len() >= MAX_CACHED_IMAGE_ENTRIES
            || self.total_bytes.saturating_add(byte_count) > MAX_CACHED_IMAGE_BYTES
        {
            return;
        }

        self.total_bytes += byte_count;
        self.entries
            .insert(key.clone(), CachedImage { bitmap, byte_count });
        self.recency.push_back(key);
    }
}

#[derive(Default)]
struct ImagePageBudget {
    generation: u64,
    downloaded_bytes: usize,
    reserved_download_bytes: usize,
    decoded_bytes: usize,
    requested_resources: HashSet<ImageCacheKey>,
    decoded_resources: HashSet<ImageCacheKey>,
}

impl ImagePageBudget {
    fn reserve_download(&mut self) -> Option<usize> {
        let consumed = self
            .downloaded_bytes
            .checked_add(self.reserved_download_bytes)?;
        let available = MAX_TOTAL_IMAGE_DOWNLOAD_BYTES.checked_sub(consumed)?;

        if available == 0 {
            return None;
        }

        let reservation = available.min(MAX_IMAGE_RESPONSE_BYTES);
        self.reserved_download_bytes = self.reserved_download_bytes.checked_add(reservation)?;

        Some(reservation)
    }

    fn settle_download(
        &mut self,
        reserved_bytes: usize,
        received_bytes: usize,
    ) -> Result<(), String> {
        let Some(remaining_reservations) = self.reserved_download_bytes.checked_sub(reserved_bytes)
        else {
            return Err("image download reservation accounting underflow".to_owned());
        };

        self.reserved_download_bytes = remaining_reservations;

        let next_total = self
            .downloaded_bytes
            .checked_add(received_bytes)
            .filter(|total| *total <= MAX_TOTAL_IMAGE_DOWNLOAD_BYTES)
            .ok_or_else(|| "per-page image download budget exceeded".to_owned())?;

        self.downloaded_bytes = next_total;
        Ok(())
    }

    fn cancel_download(&mut self, reserved_bytes: usize) {
        self.reserved_download_bytes = self.reserved_download_bytes.saturating_sub(reserved_bytes);
    }

    fn charge_decoded(&mut self, key: &ImageCacheKey, byte_count: usize) -> Result<(), String> {
        if self.decoded_resources.contains(key) {
            return Ok(());
        }

        let next_total = self
            .decoded_bytes
            .checked_add(byte_count)
            .filter(|total| *total <= MAX_TOTAL_DECODED_IMAGE_BYTES)
            .ok_or_else(|| "per-page decoded image memory budget exceeded".to_owned())?;

        self.decoded_resources.insert(key.clone());
        self.decoded_bytes = next_total;
        Ok(())
    }
}

/// One browser page and its isolated network/storage context.
///
/// A session is intended to be owned by one application/runtime thread.
/// Network workers may fetch resources concurrently, but DOM and JavaScript
/// execution happen only when methods are called on this session.
#[derive(Clone)]
struct LastLayoutRequest {
    generation: u64,
    options: LayoutOptions,
    styles: ComputedStyles,
    stylesheet_report: StylesheetLoadReport,
    fallback_font: Option<FontFace>,
}

#[derive(Debug)]
struct BrowserScriptResourceLoader {
    resource_loader: Rc<dyn BrowserResourceLoader>,
}

impl ScriptResourceLoader for BrowserScriptResourceLoader {
    fn load(
        &self,
        request: &ScriptResourceRequest,
    ) -> Result<katz_core::ScriptResourceResponse, ScriptResourceError> {
        self.resource_loader.load(request)
    }

    fn load_with_options(
        &self,
        request: &ScriptResourceRequest,
        options: &ScriptResourceFetchOptions,
    ) -> Result<katz_core::ScriptResourceFetchResponse, ScriptResourceError> {
        self.resource_loader.load_with_options(request, options)
    }

    fn start_load(
        &self,
        request: &ScriptResourceRequest,
        completion: katz_core::ScriptResourceCompletion,
    ) -> Result<(), ScriptResourceError> {
        self.resource_loader.start_load(request, completion)
    }

    fn start_load_with_options(
        &self,
        request: &ScriptResourceRequest,
        options: &ScriptResourceFetchOptions,
        completion: katz_core::ScriptResourceFetchCompletion,
    ) -> Result<(), ScriptResourceError> {
        self.resource_loader
            .start_load_with_options(request, options, completion)
    }
}

type ComputedStylesheetCacheKey = (NodeId, String, String, Option<String>);
type CachedComputedStylesheet = (String, Option<String>);

const MAX_CACHED_COMPUTED_STYLESHEETS: usize = 128;
const MAX_CACHED_COMPUTED_STYLESHEET_BYTES: usize = 16 * 1024 * 1024;

fn computed_stylesheet_cache_fits(
    current_entries: usize,
    current_bytes: usize,
    additional_bytes: usize,
) -> bool {
    current_entries < MAX_CACHED_COMPUTED_STYLESHEETS
        && current_bytes
            .checked_add(additional_bytes)
            .is_some_and(|total| total <= MAX_CACHED_COMPUTED_STYLESHEET_BYTES)
}

fn media_context_for_layout(
    mut media_context: MediaContext,
    options: LayoutOptions,
) -> MediaContext {
    if media_context.viewport_width_px.is_none() {
        let width = options.viewport_width_px;
        if width.is_finite() && width >= 0.0 {
            media_context.viewport_width_px = Some(width.floor().min(u32::MAX as f32) as u32);
        }
    }
    media_context
}

#[derive(Debug)]
struct BrowserComputedStyleResolver {
    resource_loader: Rc<dyn BrowserResourceLoader>,
    document_url: Url,
    media_context: Rc<Cell<MediaContext>>,
    stylesheet_cache: RefCell<HashMap<ComputedStylesheetCacheKey, CachedComputedStylesheet>>,
    cached_stylesheet_bytes: Cell<usize>,
}

impl ComputedStyleResolver for BrowserComputedStyleResolver {
    fn resolve(
        &self,
        document: &Document,
        node_id: NodeId,
    ) -> Result<Vec<(String, String)>, JsError> {
        let media_context = self.media_context.get();
        let base_url = document_base_url(document, &self.document_url);
        let origin = self.document_url.origin().ascii_serialization();
        let links = collect_linked_stylesheets(document, &media_context);
        let mut external_stylesheets = Vec::new();

        for link in links {
            let cache_key = (
                link.node_id,
                link.href.clone(),
                base_url.as_str().to_owned(),
                link.crossorigin.clone(),
            );

            let cached = self.stylesheet_cache.borrow().get(&cache_key).cloned();

            let (body, final_url) = if let Some(cached) = cached {
                cached
            } else {
                let options = match link.crossorigin.as_deref() {
                    Some(value) if value.eq_ignore_ascii_case("use-credentials") => {
                        ScriptResourceFetchOptions {
                            mode: ScriptResourceRequestMode::Cors,
                            credentials_mode: ScriptResourceCredentialsMode::Include,
                        }
                    }
                    Some(value) if value.is_empty() || value.eq_ignore_ascii_case("anonymous") => {
                        ScriptResourceFetchOptions {
                            mode: ScriptResourceRequestMode::Cors,
                            credentials_mode: ScriptResourceCredentialsMode::SameOrigin,
                        }
                    }
                    _ => ScriptResourceFetchOptions {
                        mode: ScriptResourceRequestMode::NoCors,
                        credentials_mode: ScriptResourceCredentialsMode::SameOrigin,
                    },
                };

                let request = ScriptResourceRequest {
                    src: link.href.clone(),
                    origin: origin.clone(),
                    base_url: Some(base_url.as_str().to_owned()),
                    max_bytes: MAX_STYLESHEET_BYTES,
                };

                let fetched = match self.resource_loader.load_with_options(&request, &options) {
                    Ok(fetched) => fetched,
                    Err(_) => continue,
                };

                let response = fetched.response;
                if response.body.len() > MAX_STYLESHEET_BYTES
                    || validate_css_response(&response.content_type).is_err()
                {
                    continue;
                }

                let value = (response.body, response.final_url);
                let mut cache = self.stylesheet_cache.borrow_mut();
                let cached_bytes = self.cached_stylesheet_bytes.get();
                let body_bytes = value.0.len();
                if computed_stylesheet_cache_fits(cache.len(), cached_bytes, body_bytes) {
                    cache.insert(cache_key, value.clone());
                    self.cached_stylesheet_bytes.set(cached_bytes + body_bytes);
                }
                value
            };

            external_stylesheets.push((link.node_id, body, final_url));
        }

        let styles = compute_styles_with_external_stylesheets_and_media_and_bases(
            document,
            &external_stylesheets,
            media_context,
        );

        Ok(styles
            .get(node_id)
            .map(|style| {
                style
                    .iter()
                    .map(|(name, value)| (name.to_owned(), value.to_owned()))
                    .collect()
            })
            .unwrap_or_default())
    }
}

pub struct KatzBrowserSession {
    engine: KatzEngine,
    network: Rc<dyn BrowserResourceLoader>,
    runtime: Option<KatzDomRuntime>,
    current_url: Option<String>,
    font_cache: RefCell<FontCache>,
    font_completion_tx: Sender<FontResourceCompletion>,
    font_completion_rx: RefCell<Receiver<FontResourceCompletion>>,
    pending_fonts: RefCell<HashMap<PendingFontKey, PendingFontResource>>,
    image_cache: RefCell<ImageCache>,
    image_completion_tx: Sender<ImageResourceCompletion>,
    image_completion_rx: RefCell<Receiver<ImageResourceCompletion>>,
    media_completion_tx: Sender<MediaResourceCompletion>,
    media_completion_rx: RefCell<Receiver<MediaResourceCompletion>>,
    pending_media: RefCell<HashMap<u64, u64>>,
    next_media_request_id: Cell<u64>,
    pending_images: RefCell<HashSet<PendingImageKey>>,
    image_page_budget: RefCell<ImagePageBudget>,
    image_node_keys: RefCell<HashMap<NodeId, ImageCacheKey>>,
    image_notified: RefCell<HashMap<NodeId, ImageCacheKey>>,
    image_events_pending: RefCell<Vec<(NodeId, ImageCacheKey, &'static str)>>,
    failed_fonts: RefCell<HashMap<PendingFontKey, String>>,
    expired_font_faces: RefCell<HashSet<FontDisplayUsageKey>>,
    page_generation: u64,
    font_page_budget: RefCell<FontPageBudget>,
    last_layout_request: RefCell<Option<LastLayoutRequest>>,
    reflowed_layout: RefCell<Option<ReflowedLayout>>,
    computed_style_media_context: RefCell<Option<Rc<Cell<MediaContext>>>>,
}

impl KatzBrowserSession {
    /// Create a session with a new network loader and an isolated cookie jar.
    pub fn new() -> Result<Self, BrowserError> {
        let network = KatzNetworkLoader::new()?;
        Ok(Self::with_network_loader(network))
    }

    /// Create a session using an existing network loader.
    ///
    /// Sessions deliberately given clones of the same loader share its
    /// cookie jar and worker pool. Use `new` for isolated session storage.
    pub fn with_network_loader(network: KatzNetworkLoader) -> Self {
        Self::with_resource_loader(Rc::new(network))
    }

    /// Create a session using an injected browser-owned resource service.
    ///
    /// The service may use an in-process network loader or a broker-backed
    /// IPC transport. DOM and JavaScript execution remain on the session's
    /// owner thread.
    pub fn with_resource_loader(network: Rc<dyn BrowserResourceLoader>) -> Self {
        let (font_completion_tx, font_completion_rx) = mpsc::channel();
        let (image_completion_tx, image_completion_rx) = mpsc::channel();
        let (media_completion_tx, media_completion_rx) = mpsc::channel();

        Self {
            engine: KatzEngine::new(),
            network,
            runtime: None,
            current_url: None,
            font_cache: RefCell::new(FontCache::default()),
            font_completion_tx,
            font_completion_rx: RefCell::new(font_completion_rx),
            pending_fonts: RefCell::new(HashMap::new()),
            failed_fonts: RefCell::new(HashMap::new()),
            image_cache: RefCell::new(ImageCache::default()),
            image_completion_tx,
            image_completion_rx: RefCell::new(image_completion_rx),
            media_completion_tx,
            media_completion_rx: RefCell::new(media_completion_rx),
            pending_media: RefCell::new(HashMap::new()),
            next_media_request_id: Cell::new(1),
            pending_images: RefCell::new(HashSet::new()),
            image_page_budget: RefCell::new(ImagePageBudget::default()),
            image_node_keys: RefCell::new(HashMap::new()),
            image_notified: RefCell::new(HashMap::new()),
            image_events_pending: RefCell::new(Vec::new()),
            expired_font_faces: RefCell::new(HashSet::new()),
            page_generation: 0,
            font_page_budget: RefCell::new(FontPageBudget::default()),
            last_layout_request: RefCell::new(None),
            reflowed_layout: RefCell::new(None),
            computed_style_media_context: RefCell::new(None),
        }
    }

    fn image_sizes_for_layout(&self) -> HashMap<NodeId, (u32, u32)> {
        let node_keys = self.image_node_keys.borrow();
        let mut cache = self.image_cache.borrow_mut();

        node_keys
            .iter()
            .filter_map(|(node_id, key)| {
                cache
                    .get(key)
                    .map(|bitmap| (*node_id, (bitmap.width(), bitmap.height())))
            })
            .collect()
    }

    fn queue_image_lifecycle_event(
        &self,
        node_id: NodeId,
        key: &ImageCacheKey,
        event_type: &'static str,
        dimensions: (u32, u32),
    ) {
        {
            let mut notified = self.image_notified.borrow_mut();
            if notified.get(&node_id) == Some(key) {
                return;
            }
            notified.insert(node_id, key.clone());
        }

        if let Some(runtime) = self.runtime.as_ref() {
            runtime.set_image_intrinsic_size(node_id, dimensions.0, dimensions.1);
        }

        self.image_events_pending
            .borrow_mut()
            .push((node_id, key.clone(), event_type));
    }

    fn queue_image_lifecycle_event_for_key(
        &self,
        key: &ImageCacheKey,
        event_type: &'static str,
        dimensions: (u32, u32),
    ) {
        let node_ids: Vec<NodeId> = self
            .image_node_keys
            .borrow()
            .iter()
            .filter_map(|(node_id, candidate)| (candidate == key).then_some(*node_id))
            .collect();

        for node_id in node_ids {
            self.queue_image_lifecycle_event(node_id, key, event_type, dimensions);
        }
    }

    fn dispatch_pending_image_events(&mut self, report: &mut ImageCompletionReport) {
        let pending = std::mem::take(&mut *self.image_events_pending.borrow_mut());

        for (node_id, key, event_type) in pending {
            if self.image_node_keys.borrow().get(&node_id) != Some(&key) {
                continue;
            }

            let Some(runtime) = self.runtime.as_mut() else {
                continue;
            };

            if let Err(error) = runtime.dispatch_image_resource_event(node_id, event_type) {
                report.errors.push(format!(
                    "image {event_type} event dispatch failed: {error:?}"
                ));
            }
        }
    }

    /// Return decoded images and live canvas surfaces for the active page,
    /// keyed by DOM node index.
    pub fn images_for_render(&self) -> HashMap<usize, Arc<ImageBitmap>> {
        let mut images = {
            let node_keys = self.image_node_keys.borrow();
            let mut cache = self.image_cache.borrow_mut();

            node_keys
                .iter()
                .filter_map(|(node_id, key)| cache.get(key).map(|bitmap| (node_id.index(), bitmap)))
                .collect::<HashMap<_, _>>()
        };

        if let Some(runtime) = self.runtime.as_ref() {
            for (node_id, width, height, rgba) in runtime.canvas_surfaces_for_render() {
                if width == 0 || height == 0 {
                    continue;
                }

                if let Ok(bitmap) = ImageBitmap::from_rgba8(width, height, rgba) {
                    images.insert(node_id.index(), Arc::new(bitmap));
                }
            }
        }

        images
    }

    /// Discover HTML images and submit bounded asynchronous resource requests.
    ///
    /// The network workers only fetch bytes. Decoding and cache mutation are
    /// performed on the browser-session owner thread.
    fn schedule_image_requests(&self) {
        let Some(runtime) = self.runtime.as_ref() else {
            self.image_node_keys.borrow_mut().clear();
            return;
        };

        let Some(document_url) = self
            .current_url
            .as_deref()
            .and_then(|value| Url::parse(value).ok())
        else {
            self.image_node_keys.borrow_mut().clear();
            return;
        };

        let document = runtime.document();
        let base_url = document_base_url(&document, &document_url);
        let origin = document_url.origin().ascii_serialization();

        let mut discovered = Vec::new();
        let mut stack = vec![document.root()];

        while let Some(node_id) = stack.pop() {
            let Some(node) = document.get(node_id) else {
                continue;
            };

            if let Some(element) = node.element() {
                if element.namespace == ElementNamespace::Html
                    && element.tag_name.eq_ignore_ascii_case("img")
                {
                    let attribute = |name: &str| {
                        element
                            .attributes
                            .iter()
                            .find(|attribute| attribute.name.eq_ignore_ascii_case(name))
                            .map(|attribute| attribute.value.clone())
                    };

                    if let Some(src) = attribute("src") {
                        if !src.trim().is_empty() {
                            discovered.push((node_id, src, attribute("crossorigin")));
                        }
                    }
                }
            }

            stack.extend(node.children().iter().rev().copied());
        }

        // Include detached Image objects retained by live JavaScript references.
        if let Ok(candidates) = runtime.image_resource_candidates() {
            for (node_id, src, crossorigin) in candidates {
                if !discovered
                    .iter()
                    .any(|(existing, _, _)| *existing == node_id)
                {
                    discovered.push((node_id, src, crossorigin));
                }
            }
        }

        let mut node_keys = HashMap::new();

        for (node_id, src, crossorigin) in discovered {
            let Ok(mut image_url) = base_url.join(src.trim()) else {
                continue;
            };

            if !matches!(image_url.scheme(), "http" | "https") {
                continue;
            }

            image_url.set_fragment(None);

            let options = match crossorigin.as_deref() {
                None => ScriptResourceFetchOptions {
                    mode: ScriptResourceRequestMode::NoCors,
                    credentials_mode: ScriptResourceCredentialsMode::SameOrigin,
                },
                Some(value) if value.eq_ignore_ascii_case("use-credentials") => {
                    ScriptResourceFetchOptions {
                        mode: ScriptResourceRequestMode::Cors,
                        credentials_mode: ScriptResourceCredentialsMode::Include,
                    }
                }
                Some(_) => ScriptResourceFetchOptions {
                    mode: ScriptResourceRequestMode::Cors,
                    credentials_mode: ScriptResourceCredentialsMode::SameOrigin,
                },
            };
            let key = image_cache_key(origin.clone(), image_url.as_str().to_owned(), options);
            let pending_key = (self.page_generation, key.clone());

            // A cache hit needs no network request but still consumes this
            // page's decoded-memory allowance.
            let cached = self.image_cache.borrow_mut().get(&key);

            if let Some(bitmap) = cached {
                let charged = self
                    .image_page_budget
                    .borrow_mut()
                    .charge_decoded(&key, bitmap.rgba_bytes().len())
                    .is_ok();

                if charged {
                    node_keys.insert(node_id, key.clone());
                    self.queue_image_lifecycle_event(
                        node_id,
                        &key,
                        "load",
                        (bitmap.width(), bitmap.height()),
                    );
                }
                continue;
            }

            if self.pending_images.borrow().contains(&pending_key) {
                node_keys.insert(node_id, key);
                continue;
            }

            // Do not repeatedly retry failed resources during the same page.
            let first_request = {
                let mut budget = self.image_page_budget.borrow_mut();

                if budget.requested_resources.contains(&key)
                    || budget.requested_resources.len() >= MAX_IMAGES_PER_PAGE
                {
                    false
                } else {
                    budget.requested_resources.insert(key.clone());
                    true
                }
            };

            if !first_request {
                continue;
            }

            let pending_count = self
                .pending_images
                .borrow()
                .iter()
                .filter(|(generation, _)| *generation == self.page_generation)
                .count();

            if pending_count >= MAX_PENDING_IMAGE_REQUESTS {
                self.image_page_budget
                    .borrow_mut()
                    .requested_resources
                    .remove(&key);
                continue;
            }

            let Some(reserved_bytes) = self.image_page_budget.borrow_mut().reserve_download()
            else {
                self.image_page_budget
                    .borrow_mut()
                    .requested_resources
                    .remove(&key);
                continue;
            };

            let request = ScriptResourceRequest {
                src: image_url.as_str().to_owned(),
                origin: origin.clone(),
                base_url: None,
                max_bytes: reserved_bytes,
            };

            self.pending_images.borrow_mut().insert(pending_key.clone());

            let completion_tx = self.image_completion_tx.clone();
            let completion_key = key.clone();
            let generation = self.page_generation;

            match self.network.start_load_binary_resource(
                &request,
                &options,
                Box::new(move |result| {
                    let _ = completion_tx.send(ImageResourceCompletion {
                        generation,
                        key: completion_key,
                        reserved_bytes,
                        result,
                    });
                }),
            ) {
                Ok(()) => {
                    node_keys.insert(node_id, key);
                }
                Err(error) => {
                    self.pending_images.borrow_mut().remove(&pending_key);
                    self.image_page_budget
                        .borrow_mut()
                        .cancel_download(reserved_bytes);
                    self.image_page_budget
                        .borrow_mut()
                        .requested_resources
                        .remove(&key);
                    node_keys.insert(node_id, key.clone());
                    self.queue_image_lifecycle_event(node_id, &key, "error", (0, 0));
                    eprintln!("Image request could not be scheduled: {error:?}");
                }
            }
        }

        self.image_notified
            .borrow_mut()
            .retain(|node_id, notified_key| {
                node_keys
                    .get(node_id)
                    .is_some_and(|current_key| current_key == notified_key)
            });
        *self.image_node_keys.borrow_mut() = node_keys;
    }

    /// Navigate to an absolute HTTP or HTTPS URL.
    ///
    /// The old page remains active if the request, document validation, or
    /// runtime construction fails. Only UTF-8 `text/html` documents are
    /// currently accepted. Parser-blocking and deferred scripts complete
    /// before this method returns; async scripts may complete later.
    pub fn navigate(&mut self, address: &str) -> Result<NavigationReport, BrowserError> {
        let requested_url =
            Url::parse(address).map_err(|error| BrowserError::InvalidUrl(error.to_string()))?;

        if !matches!(requested_url.scheme(), "http" | "https") {
            return Err(BrowserError::UnsupportedScheme(
                requested_url.scheme().to_owned(),
            ));
        }

        let response = self.network.load_document(&requested_url)?;
        self.navigate_with_response(&requested_url, response)
    }

    /// Install a document response fetched and authorized by the browser host.
    ///
    /// The renderer receives only the decoded document response. Its configured
    /// resource loader remains responsible for broker-mediated subresources.
    /// The previous document is preserved if validation, parsing, or initial
    /// script execution fails.
    pub fn navigate_with_response(
        &mut self,
        requested_url: &Url,
        response: ScriptResourceResponse,
    ) -> Result<NavigationReport, BrowserError> {
        if !matches!(requested_url.scheme(), "http" | "https")
            || requested_url.host_str().is_none()
            || !requested_url.username().is_empty()
            || requested_url.password().is_some()
        {
            return Err(BrowserError::InvalidUrl(
                "requested document URL is not a valid HTTP(S) URL".to_owned(),
            ));
        }

        validate_html_response(&response.content_type)?;

        if response.body.len() > katz_net::MAX_DOCUMENT_BYTES {
            return Err(BrowserError::Network(ScriptResourceError::TooLarge {
                limit: katz_net::MAX_DOCUMENT_BYTES,
            }));
        }

        let final_url = response
            .final_url
            .as_deref()
            .ok_or(BrowserError::MissingFinalUrl)
            .and_then(|value| {
                Url::parse(value).map_err(|error| BrowserError::InvalidUrl(error.to_string()))
            })?;

        if !matches!(final_url.scheme(), "http" | "https")
            || final_url.host_str().is_none()
            || !final_url.username().is_empty()
            || final_url.password().is_some()
        {
            return Err(BrowserError::InvalidUrl(
                "final document URL is not a valid HTTP(S) URL".to_owned(),
            ));
        }

        let loader: Rc<dyn ScriptResourceLoader> = Rc::new(BrowserScriptResourceLoader {
            resource_loader: Rc::clone(&self.network),
        });

        let style_media_context = Rc::new(Cell::new(MediaContext::default()));
        let computed_style_resolver: Rc<dyn ComputedStyleResolver> =
            Rc::new(BrowserComputedStyleResolver {
                resource_loader: Rc::clone(&self.network),
                document_url: final_url.clone(),
                media_context: Rc::clone(&style_media_context),
                stylesheet_cache: RefCell::new(HashMap::new()),
                cached_stylesheet_bytes: Cell::new(0),
            });

        let mut candidate = self
            .engine
            .parse_html_runtime_with_resource_loader_and_computed_style_resolver(
                &response.body,
                Some(final_url.as_str().to_owned()),
                loader,
                computed_style_resolver,
            )?;

        // Execute initial parser scripts before replacing the active document.
        // Failed candidate navigation therefore leaves the previous page intact.
        let scripts = candidate.execute_inline_scripts()?;

        let final_url = final_url.to_string();
        self.runtime = Some(candidate);
        *self.computed_style_media_context.borrow_mut() = Some(style_media_context);
        self.current_url = Some(final_url.clone());

        self.page_generation = self.page_generation.saturating_add(1);
        *self.font_page_budget.borrow_mut() = FontPageBudget {
            generation: self.page_generation,
            ..FontPageBudget::default()
        };
        *self.image_page_budget.borrow_mut() = ImagePageBudget {
            generation: self.page_generation,
            ..ImagePageBudget::default()
        };
        self.image_node_keys.borrow_mut().clear();
        self.image_notified.borrow_mut().clear();
        self.image_events_pending.borrow_mut().clear();
        self.failed_fonts.borrow_mut().clear();
        self.expired_font_faces.borrow_mut().clear();
        self.last_layout_request.borrow_mut().take();
        self.reflowed_layout.borrow_mut().take();

        Ok(NavigationReport {
            requested_url: requested_url.to_string(),
            final_url,
            scripts,
        })
    }

    /// Fetch linked stylesheets and compute the document's current styles.
    ///
    /// Dynamically inserted and modified links are observed each time this
    /// method is called. Failed or unsupported sheets are skipped and
    /// reported; they do not fail document navigation.
    pub fn computed_styles(&self) -> Result<(ComputedStyles, StylesheetLoadReport), BrowserError> {
        self.computed_styles_for_media(MediaContext::default())
    }

    /// Fetch applicable linked stylesheets and compute styles for a media context.
    pub fn computed_styles_for_media(
        &self,
        media_context: MediaContext,
    ) -> Result<(ComputedStyles, StylesheetLoadReport), BrowserError> {
        if let Some(context) = self.computed_style_media_context.borrow().as_ref() {
            context.set(media_context);
        }

        let runtime = self.runtime.as_ref().ok_or(BrowserError::NoDocument)?;
        let document = runtime.document();

        let document_url = self
            .current_url
            .as_deref()
            .ok_or(BrowserError::NoDocument)
            .and_then(|value| {
                Url::parse(value).map_err(|error| BrowserError::InvalidUrl(error.to_string()))
            })?;

        let base_url = document_base_url(&document, &document_url);
        let origin = document_url.origin().ascii_serialization();
        let links = collect_linked_stylesheets(&document, &media_context);

        let mut report = StylesheetLoadReport {
            discovered: links.len(),
            ..StylesheetLoadReport::default()
        };
        let mut external_stylesheets = Vec::new();

        for link in links {
            let options = match link.crossorigin.as_deref() {
                Some(value) if value.eq_ignore_ascii_case("use-credentials") => {
                    ScriptResourceFetchOptions {
                        mode: ScriptResourceRequestMode::Cors,
                        credentials_mode: ScriptResourceCredentialsMode::Include,
                    }
                }
                Some(value) if value.is_empty() || value.eq_ignore_ascii_case("anonymous") => {
                    ScriptResourceFetchOptions {
                        mode: ScriptResourceRequestMode::Cors,
                        credentials_mode: ScriptResourceCredentialsMode::SameOrigin,
                    }
                }
                _ => ScriptResourceFetchOptions {
                    mode: ScriptResourceRequestMode::NoCors,
                    credentials_mode: ScriptResourceCredentialsMode::SameOrigin,
                },
            };

            let request = ScriptResourceRequest {
                src: link.href.clone(),
                origin: origin.clone(),
                base_url: Some(base_url.as_str().to_owned()),
                max_bytes: MAX_STYLESHEET_BYTES,
            };

            match self.network.load_with_options(&request, &options) {
                Ok(fetched) => {
                    if let Err(reason) = validate_css_response(&fetched.response.content_type) {
                        report.skipped += 1;
                        report.errors.push(format!("{}: {reason}", link.href));
                        continue;
                    }

                    external_stylesheets.push((
                        link.node_id,
                        fetched.response.body,
                        fetched.response.final_url,
                    ));
                    report.loaded += 1;
                }
                Err(error) => {
                    report.skipped += 1;
                    report.errors.push(format!("{}: {error:?}", link.href));
                }
            }
        }

        let styles = compute_styles_with_external_stylesheets_and_media_and_bases(
            &document,
            &external_stylesheets,
            media_context,
        );

        Ok((styles, report))
    }

    /// Consume completed font responses on the session-owning thread.
    ///
    /// Network workers only enqueue raw responses. MIME validation, font
    /// decompression, parsing, and cache mutation all happen here. When a
    /// newly loaded font is usable by the active page, this also rebuilds
    /// the most recent layout; retrieve it with `take_reflowed_layout()`.
    pub fn process_async_font_completions(&self) -> FontCompletionReport {
        self.process_async_font_completions_inner(true)
    }

    fn process_async_font_completions_inner(&self, rebuild_layout: bool) -> FontCompletionReport {
        let mut report = FontCompletionReport::default();
        let mut should_reflow = false;

        loop {
            let completion = match self.font_completion_rx.borrow().try_recv() {
                Ok(completion) => completion,
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            };

            report.completed += 1;
            let pending_key = (completion.generation, completion.key.clone());
            let pending_resource = self.pending_fonts.borrow_mut().remove(&pending_key);
            let reserved_bytes = pending_resource
                .as_ref()
                .map(|pending| pending.reserved_bytes)
                .unwrap_or(0);

            let active_page = completion.generation == self.page_generation;

            // Expiry is evaluated at completion time as well as during layout.
            // That prevents a late response from becoming usable merely because
            // the host did not request another layout while it was pending.
            let mut has_eligible_active_usage = false;

            if active_page {
                if let Some(pending) = pending_resource.as_ref() {
                    let expired = expired_font_display_usages(pending);
                    let mut expired_faces = self.expired_font_faces.borrow_mut();
                    expired_faces.extend(expired);

                    has_eligible_active_usage = pending
                        .usages
                        .keys()
                        .any(|usage| !expired_faces.contains(usage));
                }
            }

            let fetched = match completion.result {
                Ok(fetched) => fetched,
                Err(error) => {
                    if active_page {
                        self.cancel_page_download(completion.generation, reserved_bytes);
                    }

                    let message = format!("font request failed: {error:?}");
                    if active_page {
                        self.failed_fonts
                            .borrow_mut()
                            .insert(pending_key, message.clone());
                    }
                    report.failed += 1;
                    report.errors.push(message);
                    continue;
                }
            };

            // Settle the reservation before MIME validation or decoding. Thus
            // even a response that later proves invalid consumes page capacity.
            if active_page {
                if let Err(message) = self.settle_page_download(
                    completion.generation,
                    reserved_bytes,
                    fetched.response.body.len(),
                ) {
                    self.failed_fonts
                        .borrow_mut()
                        .insert(pending_key, message.clone());
                    report.failed += 1;
                    report.errors.push(message);
                    continue;
                }
            }

            if let Err(reason) = validate_font_response(&fetched.response.content_type) {
                let message = format!("font response validation failed: {reason}");
                if active_page {
                    self.failed_fonts
                        .borrow_mut()
                        .insert(pending_key, message.clone());
                }
                report.failed += 1;
                report.errors.push(message);
                continue;
            }

            let face = match FontFace::from_bytes(fetched.response.body) {
                Ok(face) => face,
                Err(error) => {
                    let message = format!("font parsing failed: {error}");
                    if active_page {
                        self.failed_fonts
                            .borrow_mut()
                            .insert(pending_key, message.clone());
                    }
                    report.failed += 1;
                    report.errors.push(message);
                    continue;
                }
            };

            let decoded_byte_count = face.byte_len();

            if active_page {
                if let Err(message) = self.charge_page_decoded(
                    completion.generation,
                    &completion.key,
                    decoded_byte_count,
                ) {
                    self.failed_fonts
                        .borrow_mut()
                        .insert(pending_key, message.clone());
                    report.failed += 1;
                    report.errors.push(message);
                    continue;
                }
            }

            // A face whose display window expired remains cached for possible
            // use by a later page, but the per-page expired-face set prevents
            // this page from switching to it.
            self.font_cache
                .borrow_mut()
                .insert(completion.key, face, decoded_byte_count);
            report.loaded += 1;

            if active_page && has_eligible_active_usage {
                should_reflow = true;
            }
        }

        if should_reflow && rebuild_layout {
            match self.reflow_last_layout() {
                Ok(Some(reflowed)) => {
                    *self.reflowed_layout.borrow_mut() = Some(reflowed);
                    report.reflowed = true;
                }
                Ok(None) => {}
                Err(error) => {
                    report
                        .reflow_errors
                        .push(format!("layout reflow failed: {error:?}"));
                }
            }
        }

        report
    }

    /// Fetch a WebM media resource asynchronously for the active document.
    ///
    /// The request uses the session's existing network loader, redirect and
    /// HTTPS policies, and its same-origin cookie context. The first version
    /// accepts only HTTP(S) URLs and buffers at most 64 MiB.
    ///
    /// The response is delivered by process_async_media_completions() on the
    /// browser-session owner thread. Network workers never mutate the session.
    pub fn request_media_resource(&self, src: &str) -> Result<u64, String> {
        self.request_media_resource_with_limit(src, MAX_MEDIA_RESOURCE_BYTES)
    }

    /// Request a media resource with an explicitly bounded response size.
    pub fn request_media_resource_with_limit(
        &self,
        src: &str,
        max_bytes: usize,
    ) -> Result<u64, String> {
        if max_bytes == 0 || max_bytes > MAX_MEDIA_RESOURCE_BYTES {
            return Err(format!(
                "Media resource limit must be between 1 and {MAX_MEDIA_RESOURCE_BYTES} bytes."
            ));
        }

        let src = src.trim();
        if src.is_empty() {
            return Err("The media URL is empty.".to_owned());
        }

        let runtime = self
            .runtime
            .as_ref()
            .ok_or_else(|| "Cannot fetch media before a document is loaded.".to_owned())?;

        let document_url = self
            .current_url
            .as_deref()
            .and_then(|value| Url::parse(value).ok())
            .ok_or_else(|| "The active document URL is unavailable.".to_owned())?;

        let document = runtime.document();
        let base_url = document_base_url(&document, &document_url);

        let mut media_url = base_url
            .join(src)
            .map_err(|error| format!("Invalid media URL: {error}"))?;

        if !matches!(media_url.scheme(), "http" | "https") {
            return Err(format!(
                "Unsupported media URL scheme: {}",
                media_url.scheme()
            ));
        }

        media_url.set_fragment(None);

        if self.pending_media.borrow().len() >= MAX_PENDING_MEDIA_REQUESTS {
            return Err("A media resource request is already in progress.".to_owned());
        }

        let request_id = self.next_media_request_id.get();
        let next_request_id = request_id
            .checked_add(1)
            .ok_or_else(|| "Media request ID space exhausted.".to_owned())?;

        let request = ScriptResourceRequest {
            src: media_url.as_str().to_owned(),
            origin: document_url.origin().ascii_serialization(),
            base_url: None,
            max_bytes,
        };

        // Native media playback uses No-CORS semantics by default. Credentials
        // are sent only for same-origin requests.
        let options = ScriptResourceFetchOptions {
            mode: ScriptResourceRequestMode::NoCors,
            credentials_mode: ScriptResourceCredentialsMode::SameOrigin,
        };

        let generation = self.page_generation;
        let completion_tx = self.media_completion_tx.clone();

        self.pending_media
            .borrow_mut()
            .insert(request_id, generation);
        self.next_media_request_id.set(next_request_id);

        match self.network.start_load_binary_resource(
            &request,
            &options,
            Box::new(move |result| {
                let _ = completion_tx.send(MediaResourceCompletion {
                    generation,
                    request_id,
                    result,
                });
            }),
        ) {
            Ok(()) => Ok(request_id),
            Err(error) => {
                self.pending_media.borrow_mut().remove(&request_id);
                Err(format!("Could not schedule media request: {error:?}"))
            }
        }
    }

    /// Drain media downloads on the browser-session owner thread.
    ///
    /// Results from previous document generations are discarded. Only
    /// video/webm responses are accepted by this initial VP9 playback path.
    pub fn process_async_media_completions(&self) -> MediaResourceCompletionReport {
        let mut report = MediaResourceCompletionReport::default();

        loop {
            let completion = match self.media_completion_rx.borrow().try_recv() {
                Ok(completion) => completion,
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            };

            report.completed += 1;

            let pending_generation = self
                .pending_media
                .borrow_mut()
                .remove(&completion.request_id);

            if pending_generation != Some(completion.generation)
                || completion.generation != self.page_generation
            {
                report.stale += 1;
                continue;
            }

            let fetched = match completion.result {
                Ok(fetched) => fetched,
                Err(error) => {
                    report.failed += 1;
                    report
                        .errors
                        .push(format!("Media request failed: {error:?}"));
                    continue;
                }
            };

            if fetched.response.body.len() > MAX_MEDIA_RESOURCE_BYTES {
                report.failed += 1;
                report.errors.push(format!(
                    "Media response exceeded the {}-byte limit.",
                    MAX_MEDIA_RESOURCE_BYTES
                ));
                continue;
            }

            let media_type = fetched
                .response
                .content_type
                .split(';')
                .next()
                .unwrap_or_default()
                .trim();

            if !media_type.eq_ignore_ascii_case("video/webm") {
                report.failed += 1;
                report.errors.push(format!(
                    "Unsupported media Content-Type: {}",
                    fetched.response.content_type
                ));
                continue;
            }

            let Some(final_url) = fetched.response.final_url else {
                report.failed += 1;
                report
                    .errors
                    .push("The media response did not contain a final URL.".to_owned());
                continue;
            };

            report.resources.push(MediaResource {
                request_id: completion.request_id,
                final_url,
                content_type: fetched.response.content_type,
                body: fetched.response.body,
            });
        }

        report
    }

    /// Process completed image downloads on the browser-session owner thread.
    ///
    /// Successful decodes are cached. If the active page has a previous layout,
    /// an updated layout is queued for retrieval through take_reflowed_layout().
    pub fn process_async_image_completions(&mut self) -> ImageCompletionReport {
        let mut report = ImageCompletionReport::default();
        let mut should_reflow = false;

        loop {
            let completion = match self.image_completion_rx.borrow().try_recv() {
                Ok(completion) => completion,
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            };

            report.completed += 1;

            let pending_key = (completion.generation, completion.key.clone());
            self.pending_images.borrow_mut().remove(&pending_key);

            let active_page = completion.generation == self.page_generation
                && self.image_page_budget.borrow().generation == completion.generation;

            let fetched = match completion.result {
                Ok(fetched) => fetched,
                Err(error) => {
                    if active_page {
                        self.image_page_budget
                            .borrow_mut()
                            .cancel_download(completion.reserved_bytes);
                        self.queue_image_lifecycle_event_for_key(&completion.key, "error", (0, 0));
                    }

                    report.failed += 1;
                    report
                        .errors
                        .push(format!("image request failed: {error:?}"));
                    continue;
                }
            };

            if active_page {
                let settle_result = self
                    .image_page_budget
                    .borrow_mut()
                    .settle_download(completion.reserved_bytes, fetched.response.body.len());

                if let Err(message) = settle_result {
                    self.queue_image_lifecycle_event_for_key(&completion.key, "error", (0, 0));
                    report.failed += 1;
                    report.errors.push(message);
                    continue;
                }
            }

            let media_type = fetched
                .response
                .content_type
                .split(';')
                .next()
                .unwrap_or_default()
                .trim();

            if !media_type.eq_ignore_ascii_case("image/png")
                && !media_type.eq_ignore_ascii_case("image/jpeg")
                && !media_type.eq_ignore_ascii_case("image/webp")
                && !media_type.eq_ignore_ascii_case("image/svg+xml")
            {
                if active_page {
                    self.queue_image_lifecycle_event_for_key(&completion.key, "error", (0, 0));
                }
                report.failed += 1;
                report.errors.push(format!(
                    "unsupported image Content-Type: {}",
                    fetched.response.content_type
                ));
                continue;
            }

            let bitmap = match katz_image::decode_image(&fetched.response.body) {
                Ok(bitmap) => bitmap,
                Err(error) => {
                    if active_page {
                        self.queue_image_lifecycle_event_for_key(&completion.key, "error", (0, 0));
                    }
                    report.failed += 1;
                    report
                        .errors
                        .push(format!("image decoding failed: {error}"));
                    continue;
                }
            };

            if active_page {
                if let Err(message) = self
                    .image_page_budget
                    .borrow_mut()
                    .charge_decoded(&completion.key, bitmap.rgba_bytes().len())
                {
                    self.queue_image_lifecycle_event_for_key(&completion.key, "error", (0, 0));
                    report.failed += 1;
                    report.errors.push(message);
                    continue;
                }
            }

            let dimensions = (bitmap.width(), bitmap.height());
            self.image_cache
                .borrow_mut()
                .insert(completion.key.clone(), Arc::new(bitmap));
            if active_page {
                self.queue_image_lifecycle_event_for_key(&completion.key, "load", dimensions);
            }

            report.loaded += 1;

            if active_page {
                should_reflow = true;
            }
        }

        self.dispatch_pending_image_events(&mut report);

        if should_reflow {
            match self.reflow_last_layout() {
                Ok(Some(reflowed)) => {
                    *self.reflowed_layout.borrow_mut() = Some(reflowed);
                    report.reflowed = true;
                }
                Ok(None) => {}
                Err(error) => {
                    report
                        .errors
                        .push(format!("image-triggered layout reflow failed: {error:?}"));
                }
            }
        }

        report
    }

    fn reserve_page_download(&self, generation: u64) -> Result<usize, String> {
        let mut budget = self.font_page_budget.borrow_mut();

        if budget.generation != generation {
            return Err("font page changed before the request was scheduled".to_owned());
        }

        budget.reserve_download().ok_or_else(|| {
            format!(
                "total downloaded font data plus pending reservations would exceed the {}-byte page limit",
                MAX_TOTAL_FONT_BYTES
            )
        })
    }

    fn settle_page_download(
        &self,
        generation: u64,
        reserved_bytes: usize,
        received_bytes: usize,
    ) -> Result<(), String> {
        let mut budget = self.font_page_budget.borrow_mut();

        if budget.generation != generation {
            return Ok(());
        }

        budget.settle_download(reserved_bytes, received_bytes)
    }

    fn cancel_page_download(&self, generation: u64, reserved_bytes: usize) {
        let mut budget = self.font_page_budget.borrow_mut();

        if budget.generation == generation {
            budget.cancel_download(reserved_bytes);
        }
    }

    fn charge_page_decoded(
        &self,
        generation: u64,
        key: &FontCacheKey,
        byte_count: usize,
    ) -> Result<(), String> {
        let mut budget = self.font_page_budget.borrow_mut();

        if budget.generation != generation || budget.decoded_resources.contains(key) {
            return Ok(());
        }

        let next_total = font_page_total(budget.decoded_bytes, byte_count).ok_or_else(|| {
            format!(
                "total decoded font data would exceed the {}-byte page limit",
                MAX_TOTAL_FONT_BYTES
            )
        })?;

        budget.decoded_resources.insert(key.clone());
        budget.decoded_bytes = next_total;
        Ok(())
    }

    /// Fetch and validate the applicable CSS @font-face resources.
    ///
    /// Font failures are recorded independently and never abort page layout.
    fn load_font_faces(
        &self,
        styles: &ComputedStyles,
        discovery_layout: &LayoutTree,
    ) -> (Vec<LoadedFontFace>, FontLoadReport) {
        let declarations = styles.font_faces();
        let mut report = FontLoadReport {
            discovered: declarations.len(),
            ..FontLoadReport::default()
        };
        let mut loaded_fonts = Vec::new();

        let Some(document_url) = self
            .current_url
            .as_deref()
            .and_then(|value| Url::parse(value).ok())
        else {
            report.skipped = declarations.len();
            report
                .errors
                .push("Font loading requires an active document URL.".to_owned());
            return (loaded_fonts, report);
        };

        let Some(runtime) = self.runtime.as_ref() else {
            report.skipped = declarations.len();
            return (loaded_fonts, report);
        };

        let document = runtime.document();
        let page_base_url = document_base_url(&document, &document_url);
        let origin = document_url.origin().ascii_serialization();
        let required_faces =
            collect_required_font_face_indices(&document, styles, discovery_layout);

        for (rule_index, rule) in declarations.iter().take(MAX_FONT_FACES).enumerate() {
            if !required_faces.contains(&rule_index) {
                report.unused += 1;
                report.statuses.push(FontFaceLoadStatus {
                    family: rule.font_family.clone(),
                    state: FontFaceLoadState::Unused,
                });
                continue;
            }

            let candidates = font_source_urls(&rule.src);
            if candidates.is_empty() {
                report.skipped += 1;
                report.errors.push(format!(
                    "{}: no supported URL source in @font-face src",
                    rule.font_family
                ));
                report.statuses.push(FontFaceLoadStatus {
                    family: rule.font_family.clone(),
                    state: FontFaceLoadState::Failed,
                });
                continue;
            }

            let base_url = rule
                .base_url
                .as_deref()
                .and_then(|value| Url::parse(value).ok())
                .unwrap_or_else(|| page_base_url.clone());

            let mut loaded_face = None;
            let mut pending_phase = None;
            let mut last_error = "no usable font source".to_owned();

            for source in candidates {
                let mut font_url = match Url::parse(&source) {
                    Ok(url) => url,
                    Err(_) => match base_url.join(&source) {
                        Ok(url) => url,
                        Err(error) => {
                            last_error = format!("invalid font URL: {error}");
                            continue;
                        }
                    },
                };

                // URL fragments are not sent in HTTP requests.
                font_url.set_fragment(None);

                // Partition cache entries by requesting page origin.
                let cache_key = (origin.clone(), font_url.as_str().to_owned());
                let pending_key = (self.page_generation, cache_key.clone());
                let display_key = FontDisplayUsageKey {
                    generation: self.page_generation,
                    resource: cache_key.clone(),
                    family: rule.font_family.clone(),
                    weight: rule.font_weight.clone(),
                    style: rule.font_style.clone(),
                    unicode_range: rule.unicode_range.clone(),
                    font_display: rule.font_display,
                };

                // Once this particular face expires, a later cache hit must
                // not make it usable again on the same page.
                if self.expired_font_faces.borrow().contains(&display_key) {
                    pending_phase = Some(FontDisplayPhase::Failure);
                    break;
                }

                if let Some((face, byte_count)) = self.font_cache.borrow_mut().get(&cache_key) {
                    if let Err(reason) =
                        self.charge_page_decoded(self.page_generation, &cache_key, byte_count)
                    {
                        last_error = reason;
                        break;
                    }

                    loaded_face = Some(LoadedFontFace {
                        family: rule.font_family.clone(),
                        weight: rule.font_weight.clone(),
                        style: rule.font_style.clone(),
                        unicode_range: rule.unicode_range.clone(),
                        face,
                    });
                    report.cache_hits += 1;
                    break;
                }

                let existing_phase = {
                    let mut pending = self.pending_fonts.borrow_mut();
                    pending.get_mut(&pending_key).map(|resource| {
                        let started_at = *resource
                            .usages
                            .entry(display_key.clone())
                            .or_insert_with(Instant::now);
                        font_display_phase(rule.font_display, started_at.elapsed())
                    })
                };

                if let Some(phase) = existing_phase {
                    if phase == FontDisplayPhase::Failure {
                        self.expired_font_faces.borrow_mut().insert(display_key);
                    }
                    pending_phase = Some(phase);
                    break;
                }

                if let Some(error) = self.failed_fonts.borrow().get(&pending_key).cloned() {
                    last_error = error;
                    continue;
                }

                // Count both running jobs and completed responses waiting for
                // the owner thread. This keeps the completion queue bounded.
                if self.pending_fonts.borrow().len() >= MAX_PENDING_FONT_REQUESTS {
                    pending_phase = Some(FontDisplayPhase::Block);
                    break;
                }

                let reserved_bytes = match self.reserve_page_download(self.page_generation) {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        last_error = error;
                        break;
                    }
                };

                let request = ScriptResourceRequest {
                    src: font_url.as_str().to_owned(),
                    origin: origin.clone(),
                    base_url: None,
                    max_bytes: reserved_bytes,
                };

                let options = ScriptResourceFetchOptions {
                    mode: ScriptResourceRequestMode::Cors,
                    credentials_mode: ScriptResourceCredentialsMode::SameOrigin,
                };

                let started_at = Instant::now();
                let mut usages = HashMap::new();
                usages.insert(display_key, started_at);

                self.pending_fonts.borrow_mut().insert(
                    pending_key.clone(),
                    PendingFontResource {
                        reserved_bytes,
                        usages,
                    },
                );

                let completion_tx = self.font_completion_tx.clone();
                let completion_key = cache_key.clone();
                let generation = self.page_generation;

                let submitted = self.network.start_load_binary_resource(
                    &request,
                    &options,
                    Box::new(move |result| {
                        let _ = completion_tx.send(FontResourceCompletion {
                            generation,
                            key: completion_key,
                            result,
                        });
                    }),
                );

                match submitted {
                    Ok(()) => {
                        pending_phase =
                            Some(font_display_phase(rule.font_display, started_at.elapsed()));
                        break;
                    }
                    Err(error) => {
                        self.pending_fonts.borrow_mut().remove(&pending_key);
                        self.cancel_page_download(self.page_generation, reserved_bytes);
                        let message = format!("font request could not be scheduled: {error:?}");
                        self.failed_fonts
                            .borrow_mut()
                            .insert(pending_key, message.clone());
                        last_error = message;
                    }
                }
            }

            if let Some(face) = loaded_face {
                loaded_fonts.push(face);
                report.loaded += 1;
                report.statuses.push(FontFaceLoadStatus {
                    family: rule.font_family.clone(),
                    state: FontFaceLoadState::Loaded,
                });
            } else if pending_phase == Some(FontDisplayPhase::Failure) {
                report.skipped += 1;
                report.statuses.push(FontFaceLoadStatus {
                    family: rule.font_family.clone(),
                    state: FontFaceLoadState::Expired,
                });
            } else if let Some(phase) = pending_phase {
                report.pending += 1;
                report.statuses.push(FontFaceLoadStatus {
                    family: rule.font_family.clone(),
                    state: FontFaceLoadState::Pending(phase),
                });
            } else {
                report.skipped += 1;
                report
                    .errors
                    .push(format!("{}: {last_error}", rule.font_family));
                report.statuses.push(FontFaceLoadStatus {
                    family: rule.font_family.clone(),
                    state: FontFaceLoadState::Failed,
                });
            }
        }

        if declarations.len() > MAX_FONT_FACES {
            let excess = declarations.len() - MAX_FONT_FACES;
            report.skipped += excess;
            report.errors.push(format!(
                "{excess} @font-face declarations skipped because the per-page limit is {MAX_FONT_FACES}."
            ));
        }

        (loaded_fonts, report)
    }

    /// Take a replacement layout produced by asynchronous font completion.
    ///
    /// Call this after `process_async_font_completions()` returns
    /// `reflowed == true`. The result is one-shot; a second call returns None.
    pub fn take_reflowed_layout(&self) -> Option<ReflowedLayout> {
        self.reflowed_layout.borrow_mut().take()
    }

    fn remember_layout_request(
        &self,
        options: LayoutOptions,
        styles: ComputedStyles,
        stylesheet_report: StylesheetLoadReport,
        fallback_font: Option<FontFace>,
    ) {
        *self.last_layout_request.borrow_mut() = Some(LastLayoutRequest {
            generation: self.page_generation,
            options,
            styles,
            stylesheet_report,
            fallback_font,
        });

        self.reflowed_layout.borrow_mut().take();
    }

    fn reflow_last_layout(&self) -> Result<Option<ReflowedLayout>, BrowserError> {
        let request = self.last_layout_request.borrow().clone();
        let Some(request) = request else {
            return Ok(None);
        };

        if request.generation != self.page_generation || self.runtime.is_none() {
            return Ok(None);
        }

        // Reuse the style snapshot from the original layout. In particular,
        // do not fetch external stylesheets again just because a font arrived.
        let styles = request.styles;
        let mut report = request.stylesheet_report;
        let runtime = self.runtime.as_ref().ok_or(BrowserError::NoDocument)?;
        let document = runtime.document();
        self.schedule_image_requests();
        let image_sizes = self.image_sizes_for_layout();

        let discovery_layout = layout_document_with_fonts_and_image_sizes(
            &document,
            &styles,
            request.options,
            &[],
            request.fallback_font.as_ref(),
            &image_sizes,
        );

        let (fonts, font_report) = self.load_font_faces(&styles, &discovery_layout);
        report.fonts = font_report;

        let layout = layout_document_with_fonts_and_image_sizes(
            &document,
            &styles,
            request.options,
            &fonts,
            request.fallback_font.as_ref(),
            &image_sizes,
        );

        Ok(Some(ReflowedLayout {
            layout,
            styles,
            report,
        }))
    }

    /// Lay out the active document using the default screen media context.
    pub fn layout(
        &self,
        options: LayoutOptions,
    ) -> Result<(LayoutTree, StylesheetLoadReport), BrowserError> {
        self.layout_for_media(options, MediaContext::default())
    }

    /// Compute styles and layout the active document in an explicit media context.
    pub fn layout_for_media(
        &self,
        options: LayoutOptions,
        media_context: MediaContext,
    ) -> Result<(LayoutTree, StylesheetLoadReport), BrowserError> {
        let styled = self.layout_for_media_with_styles(options, media_context)?;
        Ok((styled.layout, styled.report))
    }

    /// Compute a layout and return the exact style snapshot used to create it.
    ///
    /// Renderers can use this snapshot to paint CSS without fetching stylesheets
    /// or recomputing the cascade a second time.
    pub fn layout_for_media_with_styles(
        &self,
        options: LayoutOptions,
        media_context: MediaContext,
    ) -> Result<StyledLayout, BrowserError> {
        let media_context = media_context_for_layout(media_context, options);
        let _ = self.process_async_font_completions_inner(false);
        let (styles, mut report) = self.computed_styles_for_media(media_context)?;
        let runtime = self.runtime.as_ref().ok_or(BrowserError::NoDocument)?;
        let document = runtime.document();
        self.schedule_image_requests();
        let image_sizes = self.image_sizes_for_layout();
        let discovery_layout = layout_document_with_fonts_and_image_sizes(
            &document,
            &styles,
            options,
            &[],
            None,
            &image_sizes,
        );
        let (fonts, font_report) = self.load_font_faces(&styles, &discovery_layout);
        report.fonts = font_report;
        let layout = layout_document_with_fonts_and_image_sizes(
            &document,
            &styles,
            options,
            &fonts,
            None,
            &image_sizes,
        );
        self.remember_layout_request(options, styles.clone(), report.clone(), None);
        Ok(StyledLayout {
            layout,
            styles,
            report,
        })
    }

    /// Lay out the active document with a supplied font using screen media.
    pub fn layout_with_font(
        &self,
        options: LayoutOptions,
        font: &FontFace,
    ) -> Result<(LayoutTree, StylesheetLoadReport), BrowserError> {
        self.layout_for_media_with_font(options, MediaContext::default(), font)
    }

    /// Compute styles and layout using a supplied font and explicit media context.
    pub fn layout_for_media_with_font(
        &self,
        options: LayoutOptions,
        media_context: MediaContext,
        font: &FontFace,
    ) -> Result<(LayoutTree, StylesheetLoadReport), BrowserError> {
        let media_context = media_context_for_layout(media_context, options);
        let _ = self.process_async_font_completions_inner(false);
        let (styles, mut report) = self.computed_styles_for_media(media_context)?;
        let runtime = self.runtime.as_ref().ok_or(BrowserError::NoDocument)?;
        let document = runtime.document();
        self.schedule_image_requests();
        let image_sizes = self.image_sizes_for_layout();
        let discovery_layout = layout_document_with_fonts_and_image_sizes(
            &document,
            &styles,
            options,
            &[],
            Some(font),
            &image_sizes,
        );
        let (fonts, font_report) = self.load_font_faces(&styles, &discovery_layout);
        report.fonts = font_report;
        let layout = layout_document_with_fonts_and_image_sizes(
            &document,
            &styles,
            options,
            &fonts,
            Some(font),
            &image_sizes,
        );
        self.remember_layout_request(options, styles.clone(), report.clone(), Some(font.clone()));
        Ok((layout, report))
    }

    /// URL of the active document, including any redirects.
    pub fn current_url(&self) -> Option<&str> {
        self.current_url.as_deref()
    }

    /// Resolve the HTTP(S) destination of the nearest clicked HTML link.
    ///
    /// Links targeting another browsing context and download links are
    /// intentionally not activated by the single-window GUI.
    pub fn link_destination(&self, target: NodeId) -> Option<String> {
        let runtime = self.runtime.as_ref()?;
        let document = runtime.document();
        let document_url = Url::parse(self.current_url.as_deref()?).ok()?;

        resolve_link_destination(&document, target, &document_url)
            .map(|destination| destination.to_string())
    }

    /// Borrow the active DOM-backed runtime, if a document is loaded.
    pub fn runtime(&self) -> Option<&KatzDomRuntime> {
        self.runtime.as_ref()
    }

    /// Mutably borrow the active DOM-backed runtime, if a document is loaded.
    pub fn runtime_mut(&mut self) -> Option<&mut KatzDomRuntime> {
        self.runtime.as_mut()
    }

    /// Evaluate JavaScript against the active document.
    pub fn evaluate(&mut self, source: &str) -> Result<JsValue, BrowserError> {
        self.runtime
            .as_mut()
            .ok_or(BrowserError::NoDocument)?
            .evaluate(source)
            .map_err(BrowserError::JavaScript)
    }

    /// Execute completed parser-inserted async scripts on the calling thread.
    ///
    /// Call this from the same thread that owns the session/runtime. A report
    /// with zero discovered scripts means no async completion was ready.
    pub fn process_async_script_completions(&mut self) -> ScriptExecutionReport {
        self.runtime
            .as_mut()
            .map(KatzDomRuntime::process_async_script_completions)
            .unwrap_or_default()
    }

    /// Execute due JavaScript timers on the browser session's owner thread.
    pub fn process_due_timers(&mut self) -> TimerExecutionReport {
        self.runtime
            .as_mut()
            .map(KatzDomRuntime::process_due_timers)
            .unwrap_or_default()
    }

    /// Return the next JavaScript timer deadline for event-loop scheduling.
    pub fn next_timer_deadline(&self) -> Option<Instant> {
        self.runtime
            .as_ref()
            .and_then(KatzDomRuntime::next_timer_deadline)
    }

    /// Take the report for dynamically inserted scripts since the prior call.
    pub fn take_dynamic_script_report(&mut self) -> ScriptExecutionReport {
        self.runtime
            .as_mut()
            .map(|runtime| runtime.take_dynamic_script_report())
            .unwrap_or_default()
    }
}

struct LinkedStylesheet {
    node_id: NodeId,
    href: String,
    crossorigin: Option<String>,
}

fn html_attribute<'a>(document: &'a Document, id: NodeId, name: &str) -> Option<&'a str> {
    let element = document.get(id)?.element()?;

    element
        .attributes
        .iter()
        .find(|attribute| attribute.name.eq_ignore_ascii_case(name))
        .map(|attribute| attribute.value.as_str())
}

fn collect_linked_stylesheets(
    document: &Document,
    media_context: &MediaContext,
) -> Vec<LinkedStylesheet> {
    let mut links = Vec::new();
    let mut pending = vec![document.root()];

    while let Some(id) = pending.pop() {
        let Some(node) = document.get(id) else {
            continue;
        };

        if let Some(element) = node.element() {
            if element.namespace == ElementNamespace::Html
                && element.tag_name.eq_ignore_ascii_case("link")
            {
                let rel_is_stylesheet = html_attribute(document, id, "rel")
                    .unwrap_or("")
                    .split_ascii_whitespace()
                    .any(|token| token.eq_ignore_ascii_case("stylesheet"));

                let disabled = html_attribute(document, id, "disabled").is_some();
                let media = html_attribute(document, id, "media")
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();

                let type_is_css = html_attribute(document, id, "type")
                    .map(|value| {
                        let essence = value.split(';').next().unwrap_or("").trim();
                        essence.is_empty() || essence.eq_ignore_ascii_case("text/css")
                    })
                    .unwrap_or(true);

                if rel_is_stylesheet
                    && !disabled
                    && type_is_css
                    && media_query_matches(&media, media_context)
                {
                    if let Some(href) = html_attribute(document, id, "href")
                        .map(str::trim)
                        .filter(|href| !href.is_empty())
                    {
                        links.push(LinkedStylesheet {
                            node_id: id,
                            href: href.to_owned(),
                            crossorigin: html_attribute(document, id, "crossorigin")
                                .map(str::to_owned),
                        });
                    }
                }
            }
        }

        pending.extend(node.children().iter().rev().copied());
    }

    links
}

fn resolve_link_destination(
    document: &Document,
    target: NodeId,
    document_url: &Url,
) -> Option<Url> {
    if !document.is_connected(target) {
        return None;
    }

    let base_url = document_base_url(document, document_url);
    let mut current = Some(target);

    while let Some(id) = current {
        let node = document.get(id)?;
        let parent = node.parent();

        if let Some(element) = node.element() {
            let is_link = element.namespace == ElementNamespace::Html
                && (element.tag_name.eq_ignore_ascii_case("a")
                    || element.tag_name.eq_ignore_ascii_case("area"));

            if is_link {
                // Downloads and non-current browsing contexts are outside
                // the capabilities of this single-window activation path.
                if document
                    .get_attribute(id, "download")
                    .ok()
                    .flatten()
                    .is_some()
                {
                    return None;
                }

                if document
                    .get_attribute(id, "target")
                    .ok()
                    .flatten()
                    .is_some_and(|value| {
                        let value = value.trim();
                        !value.is_empty() && !value.eq_ignore_ascii_case("_self")
                    })
                {
                    return None;
                }

                let href = document.get_attribute(id, "href").ok().flatten()?;
                let destination = base_url.join(href.trim()).ok()?;

                return matches!(destination.scheme(), "http" | "https").then_some(destination);
            }
        }

        current = parent;
    }

    None
}

fn document_base_url(document: &Document, document_url: &Url) -> Url {
    let mut pending = vec![document.root()];

    while let Some(id) = pending.pop() {
        let Some(node) = document.get(id) else {
            continue;
        };

        if let Some(element) = node.element() {
            if element.namespace == ElementNamespace::Html
                && element.tag_name.eq_ignore_ascii_case("base")
            {
                if let Some(href) = html_attribute(document, id, "href") {
                    if let Ok(base) = document_url.join(href.trim()) {
                        return base;
                    }
                }
            }
        }

        pending.extend(node.children().iter().rev().copied());
    }

    document_url.clone()
}

fn validate_css_response(content_type: &str) -> Result<(), String> {
    let mut parts = content_type.split(';');
    let media_type = parts.next().unwrap_or_default().trim();

    if !media_type.eq_ignore_ascii_case("text/css") {
        return Err(format!(
            "unsupported stylesheet Content-Type: {content_type}"
        ));
    }

    for parameter in parts {
        let Some((name, value)) = parameter.trim().split_once('=') else {
            continue;
        };

        if name.trim().eq_ignore_ascii_case("charset") {
            let charset = value.trim().trim_matches('"').trim_matches(char::from(39));

            if !charset.eq_ignore_ascii_case("utf-8") && !charset.eq_ignore_ascii_case("utf8") {
                return Err(format!(
                    "unsupported stylesheet character encoding: {charset}"
                ));
            }
        }
    }

    Ok(())
}

fn validate_font_response(content_type: &str) -> Result<(), String> {
    let essence = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();

    match essence.as_str() {
        "font/ttf"
        | "font/otf"
        | "font/sfnt"
        | "font/woff"
        | "font/woff2"
        | "application/font-sfnt"
        | "application/font-woff"
        | "application/font-woff2"
        | "application/x-font-ttf"
        | "application/x-font-opentype"
        | "application/octet-stream" => Ok(()),
        _ => Err(format!("unsupported font Content-Type: {content_type}")),
    }
}

/// Split a CSS source list at commas outside quotes and parentheses.
fn split_css_source_list(source: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut depth = 0usize;
    let mut quote = None;
    let mut escaped = false;

    for (index, character) in source.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }

        if character == '\\' {
            escaped = true;
            continue;
        }

        if let Some(active) = quote {
            if character == active {
                quote = None;
            }
            continue;
        }

        match character {
            '"' | '\'' => quote = Some(character),
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(source[start..index].trim());
                start = index + character.len_utf8();
            }
            _ => {}
        }
    }

    parts.push(source[start..].trim());
    parts
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct VisibleFontUse {
    families: Vec<String>,
    weight: String,
    style: String,
}

/// Resolve inherited font properties using the same ancestor-walking
/// behavior as the layout engine.
fn inherited_font_property(
    document: &Document,
    styles: &ComputedStyles,
    id: NodeId,
    property: &str,
) -> Option<String> {
    let mut current = Some(id);

    while let Some(node_id) = current {
        let node = document.get(node_id)?;
        let parent = node.parent();

        if node.element().is_some() {
            if let Some(value) = styles.get(node_id).and_then(|style| style.get(property)) {
                match value.trim().to_ascii_lowercase().as_str() {
                    "inherit" | "unset" => {
                        current = parent;
                        continue;
                    }
                    "initial" => return None,
                    _ => return Some(value.trim().to_owned()),
                }
            }
        }

        current = parent;
    }

    None
}

/// Text nodes with fragments in the viewport or a one-viewport prefetch band.
///
/// Fragment coordinates remain document-relative. The prefetch band extends
/// one viewport above and below the current viewport so nearby scrolling does
/// not have to wait for a new font request to begin.
fn font_prefetch_text_nodes(layout: &LayoutTree) -> HashSet<NodeId> {
    let viewport = layout.viewport;
    let prefetch_distance = viewport.height.max(0.0);
    let prefetch_top = (viewport.y - prefetch_distance).max(0.0);
    let prefetch_bottom =
        (viewport.bottom() + prefetch_distance).min(layout.document_height.max(0.0));

    layout
        .fragments()
        .iter()
        .filter(|fragment| {
            !fragment.text.is_empty()
                && fragment.rect.y.is_finite()
                && fragment.rect.height.is_finite()
                && fragment.rect.bottom() >= prefetch_top
                && fragment.rect.y <= prefetch_bottom
        })
        .map(|fragment| fragment.node_id)
        .collect()
}

/// Find all @font-face declarations that may provide visible text.
///
/// All valid matching faces are retained in the loaded set. The layout engine
/// applies CSS weight/style ordering and per-glyph fallback when shaping text.
fn collect_required_font_face_indices(
    document: &Document,
    styles: &ComputedStyles,
    layout: &LayoutTree,
) -> HashSet<usize> {
    let declarations = styles.font_faces();
    let required_text_nodes = font_prefetch_text_nodes(layout);
    let mut visible_uses: HashMap<VisibleFontUse, HashSet<char>> = HashMap::new();
    let mut total_unique_characters = 0usize;
    let mut pending_nodes = vec![document.root()];

    while let Some(id) = pending_nodes.pop() {
        let Some(node) = document.get(id) else {
            continue;
        };

        if let NodeKind::Text(text) = node.kind() {
            if required_text_nodes.contains(&id)
                && !text.is_empty()
                && styles.is_visible(document, id)
            {
                if let Some(family_value) =
                    inherited_font_property(document, styles, id, "font-family")
                {
                    let families = parse_font_family_list(&family_value);

                    if !families.is_empty() {
                        let usage = VisibleFontUse {
                            families,
                            weight: inherited_font_property(document, styles, id, "font-weight")
                                .unwrap_or_else(|| "normal".to_owned()),
                            style: inherited_font_property(document, styles, id, "font-style")
                                .unwrap_or_else(|| "normal".to_owned()),
                        };

                        let characters = visible_uses.entry(usage).or_default();

                        for character in text.chars() {
                            if characters.contains(&character) {
                                continue;
                            }

                            if total_unique_characters >= MAX_FONT_DISCOVERY_CHARACTERS {
                                break;
                            }

                            characters.insert(character);
                            total_unique_characters += 1;
                        }
                    }
                }
            }
        }

        pending_nodes.extend(node.children().iter().rev().copied());
    }

    let mut required = HashSet::new();

    for (usage, characters) in visible_uses {
        for family in &usage.families {
            for (index, rule) in declarations.iter().take(MAX_FONT_FACES).enumerate() {
                if !rule.font_family.eq_ignore_ascii_case(family) {
                    continue;
                }

                // Keep lower-ranked candidates too: the layout engine may need
                // them when a preferred face does not contain a particular glyph.
                if font_face_match_rank(
                    &usage.weight,
                    &usage.style,
                    &rule.font_weight,
                    &rule.font_style,
                )
                .is_none()
                {
                    continue;
                }

                if font_face_unicode_range_matches_any(
                    &rule.unicode_range,
                    characters.iter().copied(),
                ) {
                    required.insert(index);
                }
            }
        }
    }

    required
}

/// Extract URL candidates and skip explicitly unsupported format() entries.
fn font_source_urls(source: &str) -> Vec<String> {
    split_css_source_list(source)
        .into_iter()
        .filter_map(font_url_from_source_item)
        .collect()
}

fn font_url_from_source_item(item: &str) -> Option<String> {
    let item = item.trim();
    let lower = item.to_ascii_lowercase();
    let start = lower.find("url(")?;

    if !item[..start].trim().is_empty() {
        return None;
    }

    let content_start = start + 4;
    let mut quote = None;
    let mut escaped = false;
    let mut close = None;

    for (offset, character) in item[content_start..].char_indices() {
        if escaped {
            escaped = false;
            continue;
        }

        if character == '\\' {
            escaped = true;
            continue;
        }

        if let Some(active) = quote {
            if character == active {
                quote = None;
            }
            continue;
        }

        match character {
            '"' | '\'' => quote = Some(character),
            ')' => {
                close = Some(content_start + offset);
                break;
            }
            _ => {}
        }
    }

    let close = close?;
    let raw_url = item[content_start..close].trim();
    let url = if raw_url.len() >= 2 {
        let first = raw_url.chars().next()?;
        let last = raw_url.chars().next_back()?;
        if (first == '"' || first == '\'') && first == last {
            &raw_url[first.len_utf8()..raw_url.len() - last.len_utf8()]
        } else {
            raw_url
        }
    } else {
        raw_url
    };

    if url.trim().is_empty() {
        return None;
    }

    let trailing = &item[close + 1..];
    let trailing_lower = trailing.to_ascii_lowercase();

    if let Some(format_start) = trailing_lower.find("format(") {
        let format_content = &trailing[format_start + 7..];
        let format_end = format_content.find(')')?;
        let format_value = format_content[..format_end]
            .trim()
            .trim_matches('"')
            .trim_matches('\'')
            .to_ascii_lowercase();

        if !matches!(
            format_value.as_str(),
            "truetype" | "opentype" | "woff" | "woff2"
        ) {
            return None;
        }
    }

    Some(url.trim().to_owned())
}

fn validate_html_response(content_type: &str) -> Result<(), BrowserError> {
    let mut parts = content_type.split(';');
    let media_type = parts.next().unwrap_or_default().trim();

    if !media_type.eq_ignore_ascii_case("text/html") {
        return Err(BrowserError::UnsupportedContentType(
            content_type.to_owned(),
        ));
    }

    for parameter in parts {
        let Some((name, value)) = parameter.trim().split_once('=') else {
            continue;
        };

        if name.trim().eq_ignore_ascii_case("charset") {
            let charset = value.trim().trim_matches('"').trim_matches('\'');

            if Encoding::for_label(charset.as_bytes()).is_none() {
                return Err(BrowserError::UnsupportedEncoding(charset.to_owned()));
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::{TcpListener, TcpStream},
        sync::{Arc, Mutex},
        thread,
        time::Duration,
    };

    #[test]
    fn accepts_supported_whatwg_html_character_encodings() {
        for charset in ["utf-8", "ISO-8859-1", "windows-1252", "Shift_JIS"] {
            let content_type = format!("text/html; charset={charset}");
            assert!(
                validate_html_response(&content_type).is_ok(),
                "Expected HTML charset {charset} to be accepted"
            );
        }
    }

    #[test]
    fn rejects_unknown_html_character_encodings() {
        assert!(matches!(
            validate_html_response("text/html; charset=not-a-real-encoding"),
            Err(BrowserError::UnsupportedEncoding(_))
        ));
    }

    fn http_response(status: &str, headers: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn read_request(stream: &mut TcpStream) -> String {
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();

        let mut request = Vec::new();
        let mut buffer = [0u8; 1024];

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
                Err(error) => panic!("Could not read test HTTP request: {error}"),
            }
        }

        String::from_utf8_lossy(&request).into_owned()
    }

    #[test]
    fn fetches_webm_media_resource_asynchronously() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_request(&mut stream);

                let path = request
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/");

                let reply = match path {
                    "/index.html" => http_response(
                        "200 OK",
                        "Content-Type: text/html; charset=utf-8\r\n",
                        "<html><body><p>Media fetch test</p></body></html>",
                    ),
                    "/clip.webm" => http_response(
                        "200 OK",
                        "Content-Type: video/webm\r\n",
                        "webm-payload-for-network-test",
                    ),
                    other => panic!("Unexpected media test request path: {other}"),
                };

                stream.write_all(reply.as_bytes()).unwrap();
                stream.flush().unwrap();
            }
        });

        let mut session = KatzBrowserSession::new().unwrap();
        let document_url = format!("http://{address}/index.html");
        session.navigate(&document_url).unwrap();

        let request_id = session
            .request_media_resource("clip.webm")
            .expect("media request should be scheduled");

        let deadline = Instant::now() + Duration::from_secs(4);
        let mut resource = None;

        while Instant::now() < deadline {
            let report = session.process_async_media_completions();

            assert_eq!(
                report.failed, 0,
                "media request failed: {:?}",
                report.errors
            );

            if let Some(completed) = report.resources.into_iter().next() {
                resource = Some(completed);
                break;
            }

            thread::sleep(Duration::from_millis(10));
        }

        server.join().unwrap();

        let resource = resource.expect("media request should complete before timeout");
        assert_eq!(resource.request_id, request_id);
        assert_eq!(resource.content_type, "video/webm");
        assert!(resource.final_url.ends_with("/clip.webm"));
        assert_eq!(resource.body, b"webm-payload-for-network-test");
    }

    #[test]
    fn rejects_non_webm_media_content_type() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_request(&mut stream);

                let path = request
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/");

                let reply = match path {
                    "/index.html" => http_response(
                        "200 OK",
                        "Content-Type: text/html; charset=utf-8\r\n",
                        "<html><body>Media MIME test</body></html>",
                    ),
                    "/clip.webm" => http_response(
                        "200 OK",
                        "Content-Type: video/mp4\r\n",
                        "not-a-webm-resource",
                    ),
                    other => panic!("Unexpected MIME test request path: {other}"),
                };

                stream.write_all(reply.as_bytes()).unwrap();
                stream.flush().unwrap();
            }
        });

        let mut session = KatzBrowserSession::new().unwrap();
        session
            .navigate(&format!("http://{address}/index.html"))
            .unwrap();

        session
            .request_media_resource("clip.webm")
            .expect("media request should be scheduled");

        let deadline = Instant::now() + Duration::from_secs(4);
        let mut final_report = None;

        while Instant::now() < deadline {
            let report = session.process_async_media_completions();

            if report.completed > 0 {
                final_report = Some(report);
                break;
            }

            thread::sleep(Duration::from_millis(10));
        }

        server.join().unwrap();

        let report = final_report.expect("MIME response should complete");
        assert_eq!(report.failed, 1);
        assert!(report.resources.is_empty());
        assert!(
            report
                .errors
                .iter()
                .any(|error| error.contains("video/mp4")),
            "Expected unsupported MIME error, got: {:?}",
            report.errors
        );
    }

    #[test]
    fn discards_old_media_completion_after_navigation() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (media_started_tx, media_started_rx) = std::sync::mpsc::channel();

        let server = thread::spawn(move || {
            for _ in 0..4 {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_request(&mut stream);

                let path = request
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/");

                let reply = match path {
                    "/first.html" => http_response(
                        "200 OK",
                        "Content-Type: text/html; charset=utf-8\r\n",
                        "<html><body>First page</body></html>",
                    ),
                    "/old.webm" => {
                        media_started_tx.send(()).unwrap();
                        thread::sleep(Duration::from_millis(200));
                        http_response("200 OK", "Content-Type: video/webm\r\n", "old-page-video")
                    }
                    "/second.html" => http_response(
                        "200 OK",
                        "Content-Type: text/html; charset=utf-8\r\n",
                        "<html><body>Second page</body></html>",
                    ),
                    "/new.webm" => {
                        http_response("200 OK", "Content-Type: video/webm\r\n", "new-page-video")
                    }
                    other => panic!("Unexpected navigation test request path: {other}"),
                };

                stream.write_all(reply.as_bytes()).unwrap();
                stream.flush().unwrap();
            }
        });

        let mut session = KatzBrowserSession::new().unwrap();

        session
            .navigate(&format!("http://{address}/first.html"))
            .unwrap();

        session
            .request_media_resource("old.webm")
            .expect("old-page media request should be scheduled");

        media_started_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("server should receive old media request");

        session
            .navigate(&format!("http://{address}/second.html"))
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(4);
        let mut stale_report = None;

        while Instant::now() < deadline {
            let report = session.process_async_media_completions();

            if report.completed > 0 {
                stale_report = Some(report);
                break;
            }

            thread::sleep(Duration::from_millis(10));
        }

        let report = stale_report.expect("old media completion should arrive");
        assert_eq!(report.stale, 1);
        assert!(report.resources.is_empty());
        assert_eq!(report.failed, 0);

        // Once the stale request is drained, the current page can fetch media.
        let new_request_id = session
            .request_media_resource("new.webm")
            .expect("new-page media request should be accepted");

        let deadline = Instant::now() + Duration::from_secs(4);
        let mut new_resource = None;

        while Instant::now() < deadline {
            let report = session.process_async_media_completions();

            assert_eq!(
                report.failed, 0,
                "new-page media request failed: {:?}",
                report.errors
            );

            if let Some(resource) = report.resources.into_iter().next() {
                new_resource = Some(resource);
                break;
            }

            thread::sleep(Duration::from_millis(10));
        }

        server.join().unwrap();

        let resource = new_resource.expect("new-page video should complete");
        assert_eq!(resource.request_id, new_request_id);
        assert_eq!(resource.body, b"new-page-video");
        assert!(resource.final_url.ends_with("/new.webm"));
    }

    #[test]
    fn navigation_follows_redirects_shares_cookies_and_runs_external_scripts() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let server_requests = Arc::clone(&requests);

        let server = thread::spawn(move || {
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_request(&mut stream);
                server_requests.lock().unwrap().push(request.clone());

                let path = request
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/");

                let reply = match path {
                    "/redirect" => http_response(
                        "302 Found",
                        "Location: /index.html\r\nSet-Cookie: session=abc; Path=/; HttpOnly\r\n",
                        "",
                    ),
                    "/index.html" => http_response(
                        "200 OK",
                        "Content-Type: text/html; charset=utf-8\r\n",
                        r#"<html><body><p id="status">initial</p><script src="/app.js"></script></body></html>"#,
                    ),
                    "/app.js" => http_response(
                        "200 OK",
                        "Content-Type: text/javascript\r\n",
                        r#"document.getElementById("status").textContent = "script-ran";"#,
                    ),
                    other => panic!("Unexpected request path: {other}"),
                };

                stream.write_all(reply.as_bytes()).unwrap();
                stream.flush().unwrap();
            }
        });

        let mut session = KatzBrowserSession::new().unwrap();
        let start_url = format!("http://{address}/redirect");
        let report = session.navigate(&start_url).unwrap();

        assert_eq!(report.requested_url, start_url);
        assert_eq!(report.final_url, format!("http://{address}/index.html"));
        assert_eq!(report.scripts.discovered, 1);
        assert_eq!(report.scripts.executed, 1);
        assert!(report.scripts.errors.is_empty());
        assert_eq!(session.current_url(), Some(report.final_url.as_str()));

        assert_eq!(
            session
                .evaluate(r#"document.getElementById("status").textContent"#)
                .unwrap(),
            JsValue::String("script-ran".to_owned())
        );

        server.join().expect("HTTP test server panicked");

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(requests[0].starts_with("GET /redirect "));
        assert!(requests[1].starts_with("GET /index.html "));
        assert!(requests[2].starts_with("GET /app.js "));

        for request in requests.iter().skip(1) {
            assert!(
                request
                    .to_ascii_lowercase()
                    .contains("\r\ncookie: session=abc"),
                "Expected navigation cookie to be reused for subresources: {request}"
            );
        }
    }

    #[test]
    fn session_processes_async_script_completion_on_runtime_thread() {
        use std::sync::mpsc;
        use std::time::Instant;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();

        let (async_request_tx, async_request_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();

        let server = thread::spawn(move || {
            let (mut document_stream, _) = listener.accept().unwrap();
            let document_request = read_request(&mut document_stream);
            assert!(
                document_request.starts_with("GET /index.html "),
                "Unexpected document request: {document_request}"
            );

            let html = r#"
                <html><body>
                    <p id="status">before</p>
                    <script async src="/late.js"></script>
                </body></html>
            "#;
            let document_reply =
                http_response("200 OK", "Content-Type: text/html; charset=utf-8\r\n", html);
            document_stream
                .write_all(document_reply.as_bytes())
                .unwrap();
            document_stream.flush().unwrap();

            let (mut script_stream, _) = listener.accept().unwrap();
            let script_request = read_request(&mut script_stream);
            assert!(
                script_request.starts_with("GET /late.js "),
                "Unexpected async script request: {script_request}"
            );

            async_request_tx
                .send(())
                .expect("test should still be waiting for async request");

            release_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("test did not release the delayed async response");

            let script = r#"document.getElementById("status").textContent = "async-complete";"#;
            let script_reply = http_response("200 OK", "Content-Type: text/javascript\r\n", script);
            script_stream.write_all(script_reply.as_bytes()).unwrap();
            script_stream.flush().unwrap();
        });

        let mut session = KatzBrowserSession::new().unwrap();
        let url = format!("http://{address}/index.html");
        let navigation = session.navigate(&url).unwrap();

        assert_eq!(navigation.scripts.discovered, 1);
        assert_eq!(navigation.scripts.executed, 0);
        assert!(navigation.scripts.errors.is_empty());

        async_request_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("async script request did not reach the server");

        assert_eq!(
            session
                .evaluate(r#"document.getElementById("status").textContent"#)
                .unwrap(),
            JsValue::String("before".to_owned()),
            "Async script must not execute while its response is pending"
        );

        let early_report = session.process_async_script_completions();
        assert_eq!(early_report.discovered, 0);
        assert_eq!(early_report.executed, 0);
        assert!(early_report.errors.is_empty());

        release_tx
            .send(())
            .expect("HTTP server should still be waiting for release");

        let completion_deadline = Instant::now() + Duration::from_secs(5);
        let async_report = loop {
            let report = session.process_async_script_completions();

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
        assert!(async_report.errors.is_empty());

        assert_eq!(
            session
                .evaluate(r#"document.getElementById("status").textContent"#)
                .unwrap(),
            JsValue::String("async-complete".to_owned())
        );

        server.join().expect("HTTP test server panicked");
    }

    #[test]
    fn installs_browser_fetched_document_response() {
        let mut session = KatzBrowserSession::new().unwrap();
        let requested_url = Url::parse("https://example.test/start").unwrap();

        let response = ScriptResourceResponse {
            body: r#"<p id="state">browser-fetched</p>"#.to_owned(),
            content_type: "text/html; charset=utf-8".to_owned(),
            final_url: Some("https://example.test/final/index.html".to_owned()),
        };

        let report = session
            .navigate_with_response(&requested_url, response)
            .unwrap();

        assert_eq!(report.requested_url, requested_url.as_str());
        assert_eq!(report.final_url, "https://example.test/final/index.html");
        assert_eq!(
            session.current_url(),
            Some("https://example.test/final/index.html")
        );
        assert_eq!(
            session
                .evaluate(r#"document.getElementById("state").textContent"#)
                .unwrap(),
            JsValue::String("browser-fetched".to_owned())
        );
    }

    #[test]
    fn rejected_browser_fetched_document_preserves_previous_document() {
        let mut session = KatzBrowserSession::new().unwrap();
        let original_url = Url::parse("https://example.test/first").unwrap();

        session
            .navigate_with_response(
                &original_url,
                ScriptResourceResponse {
                    body: r#"<p id="state">previous-page</p>"#.to_owned(),
                    content_type: "text/html; charset=utf-8".to_owned(),
                    final_url: Some(original_url.to_string()),
                },
            )
            .unwrap();

        let replacement_url = Url::parse("https://example.test/replacement").unwrap();
        let error = session
            .navigate_with_response(
                &replacement_url,
                ScriptResourceResponse {
                    body: "not HTML".to_owned(),
                    content_type: "text/plain".to_owned(),
                    final_url: Some(replacement_url.to_string()),
                },
            )
            .unwrap_err();

        assert!(matches!(error, BrowserError::UnsupportedContentType(_)));
        assert_eq!(session.current_url(), Some(original_url.as_str()));
        assert_eq!(
            session
                .evaluate(r#"document.getElementById("state").textContent"#)
                .unwrap(),
            JsValue::String("previous-page".to_owned())
        );
    }

    #[test]
    fn failed_navigation_preserves_the_previous_document() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            for (path, status, content_type, body) in [
                (
                    "/good",
                    "200 OK",
                    "Content-Type: text/html; charset=utf-8\r\n",
                    r#"<p id="state">previous-page</p>"#,
                ),
                (
                    "/not-html",
                    "200 OK",
                    "Content-Type: text/plain; charset=utf-8\r\n",
                    "This is not HTML",
                ),
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_request(&mut stream);
                assert!(
                    request.starts_with(&format!("GET {path} ")),
                    "Unexpected request: {request}"
                );

                let reply = http_response(status, content_type, body);
                stream.write_all(reply.as_bytes()).unwrap();
                stream.flush().unwrap();
            }
        });

        let mut session = KatzBrowserSession::new().unwrap();

        let good_url = format!("http://{address}/good");
        session.navigate(&good_url).unwrap();

        let bad_url = format!("http://{address}/not-html");
        let error = session.navigate(&bad_url).unwrap_err();

        assert!(
            matches!(error, BrowserError::UnsupportedContentType(_)),
            "Unexpected navigation error: {error:?}"
        );
        assert_eq!(session.current_url(), Some(good_url.as_str()));
        assert_eq!(
            session
                .evaluate(r#"document.getElementById("state").textContent"#)
                .unwrap(),
            JsValue::String("previous-page".to_owned())
        );

        server.join().expect("HTTP test server panicked");
    }
}

#[cfg(test)]
mod external_stylesheet_loading_tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::{TcpListener, TcpStream},
        thread,
        time::{Duration, Instant},
    };

    fn read_request(stream: &mut TcpStream) -> String {
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();

        let mut request = Vec::new();
        let mut buffer = [0u8; 1024];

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
                Err(error) => panic!("Could not read test HTTP request: {error}"),
            }
        }

        String::from_utf8(request).expect("HTTP request should be UTF-8")
    }

    fn respond(stream: &mut TcpStream, content_type: &str, body: &str) {
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(response.as_bytes()).unwrap();
    }

    fn respond_bytes(stream: &mut TcpStream, content_type: &str, body: &[u8]) {
        let headers = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(headers.as_bytes()).unwrap();
        stream.write_all(body).unwrap();
        stream.flush().unwrap();
    }

    fn find_id(document: &Document, id: NodeId, wanted: &str) -> Option<NodeId> {
        let node = document.get(id)?;

        if let Some(element) = node.element() {
            if element.attributes.iter().any(|attribute| {
                attribute.name.eq_ignore_ascii_case("id") && attribute.value == wanted
            }) {
                return Some(id);
            }
        }

        for child in node.children() {
            if let Some(found) = find_id(document, *child, wanted) {
                return Some(found);
            }
        }

        None
    }

    #[test]
    fn font_source_urls_recognize_woff_and_woff2_format_hints() {
        let sources = font_source_urls(
            r#"url("regular.woff2") format("woff2"),
               url("legacy.woff") format("woff"),
               url("regular.ttf") format("truetype"),
               url("unknown.bin") format("future-format")"#,
        );

        assert_eq!(
            sources,
            vec![
                "regular.woff2".to_owned(),
                "legacy.woff".to_owned(),
                "regular.ttf".to_owned(),
            ]
        );
    }

    #[test]
    fn font_display_timeline_observes_all_loading_strategies() {
        use std::time::Duration;

        let ms = Duration::from_millis;

        // Katz's initial UA-defined `auto` policy.
        assert_eq!(
            font_display_phase(FontDisplay::Auto, ms(2_999)),
            FontDisplayPhase::Block
        );
        assert_eq!(
            font_display_phase(FontDisplay::Auto, ms(3_000)),
            FontDisplayPhase::Swap
        );

        // `block`: long block period followed by unlimited swapping.
        assert_eq!(
            font_display_phase(FontDisplay::Block, ms(2_999)),
            FontDisplayPhase::Block
        );
        assert_eq!(
            font_display_phase(FontDisplay::Block, ms(3_000)),
            FontDisplayPhase::Swap
        );

        // `swap`: short block period followed by unlimited swapping.
        assert_eq!(
            font_display_phase(FontDisplay::Swap, ms(99)),
            FontDisplayPhase::Block
        );
        assert_eq!(
            font_display_phase(FontDisplay::Swap, ms(100)),
            FontDisplayPhase::Swap
        );
        assert_eq!(
            font_display_phase(FontDisplay::Swap, ms(60_000)),
            FontDisplayPhase::Swap
        );

        // `fallback`: short block plus a three-second swap period.
        assert_eq!(
            font_display_phase(FontDisplay::Fallback, ms(100)),
            FontDisplayPhase::Swap
        );
        assert_eq!(
            font_display_phase(FontDisplay::Fallback, ms(3_099)),
            FontDisplayPhase::Swap
        );
        assert_eq!(
            font_display_phase(FontDisplay::Fallback, ms(3_100)),
            FontDisplayPhase::Failure
        );

        // `optional`: no swap period.
        assert_eq!(
            font_display_phase(FontDisplay::Optional, ms(99)),
            FontDisplayPhase::Block
        );
        assert_eq!(
            font_display_phase(FontDisplay::Optional, ms(100)),
            FontDisplayPhase::Failure
        );
    }

    #[test]
    fn font_response_validation_accepts_woff_mime_types() {
        assert!(validate_font_response("font/woff").is_ok());
        assert!(validate_font_response("font/woff2").is_ok());
        assert!(validate_font_response("application/font-woff").is_ok());
        assert!(validate_font_response("application/font-woff2").is_ok());
        assert!(validate_font_response("application/octet-stream").is_ok());
        assert!(validate_font_response("text/html").is_err());
    }

    #[test]
    fn font_page_budget_rejects_excess_and_integer_overflow() {
        assert_eq!(
            font_page_total(0, MAX_TOTAL_FONT_BYTES),
            Some(MAX_TOTAL_FONT_BYTES)
        );
        assert_eq!(font_page_total(100, 200), Some(300));
        assert_eq!(font_page_total(MAX_TOTAL_FONT_BYTES, 1), None);
        assert_eq!(font_page_total(10, usize::MAX), None);
    }

    #[test]
    fn font_page_budget_reserves_in_flight_downloads() {
        let mut budget = FontPageBudget {
            generation: 1,
            ..FontPageBudget::default()
        };

        let first = budget.reserve_download().unwrap();
        let second = budget.reserve_download().unwrap();
        let third = budget.reserve_download().unwrap();
        let fourth = budget.reserve_download().unwrap();

        assert_eq!(first, MAX_FONT_BYTES);
        assert_eq!(second, MAX_FONT_BYTES);
        assert_eq!(third, MAX_FONT_BYTES);
        assert_eq!(fourth, MAX_FONT_BYTES);
        assert_eq!(budget.reserved_download_bytes, MAX_TOTAL_FONT_BYTES);
        assert_eq!(budget.reserve_download(), None);

        budget.settle_download(first, 1024).unwrap();

        assert_eq!(budget.downloaded_bytes, 1024);
        assert_eq!(budget.reserved_download_bytes, 3 * MAX_FONT_BYTES);

        let remaining =
            MAX_TOTAL_FONT_BYTES - budget.downloaded_bytes - budget.reserved_download_bytes;
        assert_eq!(budget.reserve_download(), Some(remaining));
        assert_eq!(budget.reserve_download(), None);

        budget.cancel_download(second);
        assert_eq!(
            budget.reserved_download_bytes,
            MAX_TOTAL_FONT_BYTES - 1024 - MAX_FONT_BYTES
        );
    }

    #[test]
    fn expired_font_display_is_tracked_per_face_usage() {
        let now = Instant::now();
        let old_started_at = now - Duration::from_secs(4);
        let mut usages = HashMap::new();

        for display in [
            FontDisplay::Auto,
            FontDisplay::Block,
            FontDisplay::Swap,
            FontDisplay::Fallback,
            FontDisplay::Optional,
        ] {
            usages.insert(
                FontDisplayUsageKey {
                    generation: 7,
                    resource: (
                        "https://example.test".to_owned(),
                        format!("https://example.test/{display:?}.woff2"),
                    ),
                    family: format!("{display:?}"),
                    weight: "400".to_owned(),
                    style: "normal".to_owned(),
                    unicode_range: "U+0-10FFFF".to_owned(),
                    font_display: display,
                },
                old_started_at,
            );
        }

        // A face that starts using the same resource later gets a fresh timer.
        usages.insert(
            FontDisplayUsageKey {
                generation: 7,
                resource: (
                    "https://example.test".to_owned(),
                    "https://example.test/recent.woff2".to_owned(),
                ),
                family: "Recent Fallback".to_owned(),
                weight: "400".to_owned(),
                style: "normal".to_owned(),
                unicode_range: "U+0-10FFFF".to_owned(),
                font_display: FontDisplay::Fallback,
            },
            now - Duration::from_millis(500),
        );

        let pending = PendingFontResource {
            reserved_bytes: MAX_FONT_BYTES,
            usages,
        };

        let expired = expired_font_display_usages(&pending);
        let expired_displays = expired
            .iter()
            .map(|usage| usage.font_display)
            .collect::<HashSet<_>>();

        assert!(expired_displays.contains(&FontDisplay::Fallback));
        assert!(expired_displays.contains(&FontDisplay::Optional));
        assert!(!expired_displays.contains(&FontDisplay::Auto));
        assert!(!expired_displays.contains(&FontDisplay::Block));
        assert!(!expired_displays.contains(&FontDisplay::Swap));
        assert!(
            !expired
                .iter()
                .any(|usage| usage.family == "Recent Fallback"),
            "a later face use must not inherit another face's elapsed timer"
        );
    }

    #[test]
    fn svg_text_layout_features_survive_browser_image_loading() {
        let svg = br##"
            <svg xmlns="http://www.w3.org/2000/svg"
                 width="480" height="280" viewBox="0 0 480 280">
                <text x="240" y="28" text-anchor="start"
                      font-family="DejaVu Sans" font-size="22"
                      fill="#000000">Anchor</text>
                <text x="240" y="66" text-anchor="middle"
                      font-family="DejaVu Sans" font-size="22"
                      fill="#000000">Anchor</text>
                <text x="240" y="104" text-anchor="end"
                      font-family="DejaVu Sans" font-size="22"
                      fill="#000000">Anchor</text>

                <text x="8" y="145" font-family="DejaVu Sans"
                      font-size="22" letter-spacing="0"
                      fill="#000000">Katz</text>
                <text x="8" y="183" font-family="DejaVu Sans"
                      font-size="22" letter-spacing="8"
                      fill="#000000">Katz</text>

                <text font-family="DejaVu Sans" font-size="18"
                      fill="#000000">
                    <tspan x="12" y="222">First</tspan>
                    <tspan x="12" dy="28">Second</tspan>
                    <tspan dx="65" dy="0">Shifted</tspan>
                </text>
            </svg>
        "##;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(8);
            let mut requests = Vec::new();

            while requests.len() < 2 && Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let request = read_request(&mut stream);
                        let request_path = request
                            .split_ascii_whitespace()
                            .nth(1)
                            .unwrap_or("")
                            .to_owned();

                        match request_path.as_str() {
                            "/index.html" => respond(
                                &mut stream,
                                "text/html; charset=utf-8",
                                r#"<!doctype html><html><body><img id="image" src="/layout.svg"></body></html>"#,
                            ),
                            "/layout.svg" => respond_bytes(&mut stream, "image/svg+xml", svg),
                            _ => respond(
                                &mut stream,
                                "text/plain; charset=utf-8",
                                "unexpected request",
                            ),
                        }

                        requests.push(request_path);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("Test HTTP server failed: {error}"),
                }
            }

            requests
        });

        let mut session = KatzBrowserSession::new().unwrap();
        session
            .navigate(&format!("http://{address}/index.html"))
            .unwrap();

        let image_node = {
            let document = session.runtime().unwrap().document();
            find_id(&document, document.root(), "image").expect("SVG image element should exist")
        };

        session
            .layout(LayoutOptions::new(520.0))
            .expect("initial SVG page layout should succeed");

        let deadline = Instant::now() + Duration::from_secs(5);
        let report = loop {
            let report = session.process_async_image_completions();
            if report.completed > 0 {
                break report;
            }

            assert!(
                Instant::now() < deadline,
                "timed out waiting for SVG image completion"
            );
            thread::sleep(Duration::from_millis(10));
        };

        assert_eq!(report.completed, 1);
        assert_eq!(report.loaded, 1);
        assert_eq!(report.failed, 0);
        assert!(report.errors.is_empty());
        assert!(report.reflowed);

        let reflowed = session
            .take_reflowed_layout()
            .expect("SVG completion should queue an updated layout");

        let (width, height) = reflowed
            .layout
            .boxes()
            .into_iter()
            .find(|layout_box| layout_box.node_id == image_node)
            .map(|layout_box| (layout_box.content_box.width, layout_box.content_box.height))
            .expect("reflowed layout should contain the SVG image");

        assert_eq!(width, 480.0);
        assert_eq!(height, 280.0);

        let images = session.images_for_render();
        let bitmap = images
            .get(&image_node.index())
            .expect("decoded SVG bitmap should be exposed to rendering");

        assert_eq!((bitmap.width(), bitmap.height()), (480, 280));

        let bounds = |x_range: std::ops::Range<u32>, y_range: std::ops::Range<u32>| {
            let mut result: Option<(u32, u32, u32, u32)> = None;

            for y in y_range {
                for x in x_range.clone() {
                    let index = ((y * bitmap.width() + x) * 4) as usize;
                    if bitmap.rgba_bytes()[index + 3] == 0 {
                        continue;
                    }

                    result = Some(match result {
                        Some((min_x, min_y, max_x, max_y)) => {
                            (min_x.min(x), min_y.min(y), max_x.max(x), max_y.max(y))
                        }
                        None => (x, y, x, y),
                    });
                }
            }

            result
        };

        let start = bounds(0..480, 0..38).expect("start-anchored text should render");
        let middle = bounds(0..480, 38..76).expect("middle-anchored text should render");
        let end = bounds(0..480, 76..114).expect("end-anchored text should render");

        assert!(
            start.0 > middle.0 && middle.0 > end.0,
            "browser SVG anchor alignment should move left edges progressively left: {start:?}, {middle:?}, {end:?}"
        );

        let normal_spacing = bounds(0..240, 120..158).expect("normal letter spacing should render");
        let wide_spacing = bounds(0..240, 158..196).expect("expanded letter spacing should render");

        assert_eq!(normal_spacing.0, wide_spacing.0);
        assert!(
            wide_spacing.2 >= normal_spacing.2 + 15,
            "letter spacing should increase rendered text width: {normal_spacing:?} vs {wide_spacing:?}"
        );

        let first_line = bounds(0..140, 200..235).expect("first tspan line should render");
        let second_line = bounds(0..140, 235..276).expect("second tspan line should render");
        let shifted_span = bounds(140..470, 235..276).expect("dx-shifted tspan should render");

        assert!(
            second_line.1 > first_line.1,
            "dy should position the second tspan below the first: {first_line:?} vs {second_line:?}"
        );
        assert!(
            shifted_span.0 > second_line.2,
            "dx should shift the following tspan after the preceding text: {second_line:?} vs {shifted_span:?}"
        );

        let requests = server.join().expect("SVG layout test HTTP server panicked");
        assert_eq!(requests.len(), 2);
        assert!(requests.contains(&"/index.html".to_owned()));
        assert!(requests.contains(&"/layout.svg".to_owned()));
    }

    #[test]
    fn svg_text_decorations_paths_and_baselines_survive_browser_image_loading() {
        let svg = br##"
            <svg xmlns="http://www.w3.org/2000/svg"
                 width="360" height="300" viewBox="0 0 360 300">
                <text x="8" y="38" font-family="DejaVu Sans"
                      font-size="22" fill="#000000"
                      text-decoration="underline">UNDERLINE</text>
                <text x="8" y="82" font-family="DejaVu Sans"
                      font-size="22" fill="#000000"
                      text-decoration="overline">OVERLINE</text>
                <text x="8" y="126" font-family="DejaVu Sans"
                      font-size="22" fill="#000000"
                      text-decoration="line-through">LINE THROUGH</text>

                <text x="8" y="176" font-family="DejaVu Sans"
                      font-size="24" fill="#000000">
                    <tspan>BASE</tspan>
                    <tspan baseline-shift="super" font-size="16">SUPER</tspan>
                </text>
                <text x="8" y="220" font-family="DejaVu Sans"
                      font-size="24" fill="#000000">
                    <tspan>BASE</tspan>
                    <tspan baseline-shift="sub" font-size="16">SUB</tspan>
                </text>

                <defs>
                    <path id="browser-curve" d="M 180 286 C 220 198, 300 198, 352 286"/>
                </defs>
                <text font-family="DejaVu Sans" font-size="22" fill="#000000">
                    <textPath href="#browser-curve" startOffset="0%">Katz Browser</textPath>
                </text>
            </svg>
        "##;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(8);
            let mut requests = Vec::new();

            while requests.len() < 2 && Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let request = read_request(&mut stream);
                        let request_path = request
                            .split_ascii_whitespace()
                            .nth(1)
                            .unwrap_or("")
                            .to_owned();

                        match request_path.as_str() {
                            "/index.html" => respond(
                                &mut stream,
                                "text/html; charset=utf-8",
                                r#"<!doctype html><html><body><img id="image" src="/decorations.svg"></body></html>"#,
                            ),
                            "/decorations.svg" => respond_bytes(&mut stream, "image/svg+xml", svg),
                            _ => respond(
                                &mut stream,
                                "text/plain; charset=utf-8",
                                "unexpected request",
                            ),
                        }

                        requests.push(request_path);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("SVG text feature test HTTP server failed: {error}"),
                }
            }

            requests
        });

        let mut session = KatzBrowserSession::new().unwrap();
        session
            .navigate(&format!("http://{address}/index.html"))
            .unwrap();

        let image_node = {
            let document = session.runtime().unwrap().document();
            find_id(&document, document.root(), "image").expect("SVG image element should exist")
        };

        session
            .layout(LayoutOptions::new(380.0))
            .expect("initial SVG text feature page layout should succeed");

        let deadline = Instant::now() + Duration::from_secs(5);
        let report = loop {
            let report = session.process_async_image_completions();
            if report.completed > 0 {
                break report;
            }

            assert!(
                Instant::now() < deadline,
                "timed out waiting for decorated SVG image completion"
            );
            thread::sleep(Duration::from_millis(10));
        };

        assert_eq!(report.completed, 1);
        assert_eq!(report.loaded, 1);
        assert_eq!(report.failed, 0);
        assert!(report.errors.is_empty());
        assert!(report.reflowed);

        let reflowed = session
            .take_reflowed_layout()
            .expect("SVG completion should queue an updated layout");
        let (width, height) = reflowed
            .layout
            .boxes()
            .into_iter()
            .find(|layout_box| layout_box.node_id == image_node)
            .map(|layout_box| (layout_box.content_box.width, layout_box.content_box.height))
            .expect("reflowed layout should contain the SVG image");
        assert_eq!(width, 360.0);
        assert_eq!(height, 300.0);

        let images = session.images_for_render();
        let bitmap = images
            .get(&image_node.index())
            .expect("decoded SVG text feature bitmap should be exposed to rendering");
        assert_eq!((bitmap.width(), bitmap.height()), (360, 300));

        let bounds = |x_range: std::ops::Range<u32>, y_range: std::ops::Range<u32>| {
            let mut result: Option<(u32, u32, u32, u32)> = None;

            for y in y_range {
                for x in x_range.clone() {
                    let index = ((y * bitmap.width() + x) * 4) as usize;
                    if bitmap.rgba_bytes()[index + 3] == 0 {
                        continue;
                    }

                    result = Some(match result {
                        Some((min_x, min_y, max_x, max_y)) => {
                            (min_x.min(x), min_y.min(y), max_x.max(x), max_y.max(y))
                        }
                        None => (x, y, x, y),
                    });
                }
            }

            result
        };

        bounds(0..360, 0..46).expect("underlined SVG text should render in browser image");
        bounds(0..360, 46..90).expect("overlined SVG text should render in browser image");
        bounds(0..360, 90..134).expect("struck-through SVG text should render in browser image");
        bounds(0..360, 134..190).expect("superscript SVG text should render in browser image");
        bounds(0..360, 190..238).expect("subscript SVG text should render in browser image");

        let path_bounds = bounds(160..360, 200..300)
            .expect("textPath should render along the referenced browser SVG path");
        assert!(
            path_bounds.3 - path_bounds.1 > 15,
            "curved text should occupy a visibly curved vertical region: {path_bounds:?}"
        );

        let requests = server
            .join()
            .expect("SVG text feature test HTTP server panicked");
        assert_eq!(requests.len(), 2);
        assert!(requests.contains(&"/index.html".to_owned()));
        assert!(requests.contains(&"/decorations.svg".to_owned()));
    }

    #[test]
    fn svg_text_length_and_advanced_tspans_survive_browser_image_loading() {
        let svg = br##"
            <svg xmlns="http://www.w3.org/2000/svg"
                 width="420" height="310" viewBox="0 0 420 310">
                <text x="12" y="40" font-family="DejaVu Sans"
                      font-size="28" fill="#000000"
                      textLength="210" lengthAdjust="spacing">Katz</text>
                <text x="12" y="90" font-family="DejaVu Sans"
                      font-size="28" fill="#000000"
                      textLength="210" lengthAdjust="spacingAndGlyphs">Katz</text>

                <text font-family="DejaVu Sans" font-size="26" fill="#000000">
                    <tspan x="12 112 212" y="145">ABC</tspan>
                    <tspan x="12 70 128" y="205">DEF<tspan x="250">G</tspan>H</tspan>
                </text>

                <text x="80" y="285" font-family="DejaVu Sans"
                      font-size="36" fill="#000000" rotate="45">MMMM</text>
            </svg>
        "##;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(8);
            let mut requests = Vec::new();

            while requests.len() < 2 && Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let request = read_request(&mut stream);
                        let request_path = request
                            .split_ascii_whitespace()
                            .nth(1)
                            .unwrap_or("")
                            .to_owned();

                        match request_path.as_str() {
                            "/index.html" => respond(
                                &mut stream,
                                "text/html; charset=utf-8",
                                r#"<!doctype html><html><body><img id="image" src="/text-length.svg"></body></html>"#,
                            ),
                            "/text-length.svg" => respond_bytes(&mut stream, "image/svg+xml", svg),
                            _ => respond(
                                &mut stream,
                                "text/plain; charset=utf-8",
                                "unexpected request",
                            ),
                        }

                        requests.push(request_path);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("SVG text length test HTTP server failed: {error}"),
                }
            }

            requests
        });

        let mut session = KatzBrowserSession::new().unwrap();
        session
            .navigate(&format!("http://{address}/index.html"))
            .unwrap();

        let image_node = {
            let document = session.runtime().unwrap().document();
            find_id(&document, document.root(), "image").expect("SVG image element should exist")
        };

        session
            .layout(LayoutOptions::new(440.0))
            .expect("initial SVG text length page layout should succeed");

        let deadline = Instant::now() + Duration::from_secs(5);
        let report = loop {
            let report = session.process_async_image_completions();
            if report.completed > 0 {
                break report;
            }

            assert!(
                Instant::now() < deadline,
                "timed out waiting for SVG text length image completion"
            );
            thread::sleep(Duration::from_millis(10));
        };

        assert_eq!(report.completed, 1);
        assert_eq!(report.loaded, 1, "SVG image completion report: {report:?}");
        assert_eq!(report.failed, 0);
        assert!(report.errors.is_empty());
        assert!(report.reflowed);

        let reflowed = session
            .take_reflowed_layout()
            .expect("SVG completion should queue an updated layout");
        let (width, height) = reflowed
            .layout
            .boxes()
            .into_iter()
            .find(|layout_box| layout_box.node_id == image_node)
            .map(|layout_box| (layout_box.content_box.width, layout_box.content_box.height))
            .expect("reflowed layout should contain the SVG image");

        assert_eq!(width, 420.0);
        assert_eq!(height, 310.0);

        let images = session.images_for_render();
        let bitmap = images
            .get(&image_node.index())
            .expect("decoded SVG text length bitmap should be exposed to rendering");

        assert_eq!((bitmap.width(), bitmap.height()), (420, 310));

        let bounds = |x_range: std::ops::Range<u32>, y_range: std::ops::Range<u32>| {
            let mut result: Option<(u32, u32, u32, u32)> = None;

            for y in y_range {
                for x in x_range.clone() {
                    let index = ((y * bitmap.width() + x) * 4) as usize;
                    if bitmap.rgba_bytes()[index + 3] == 0 {
                        continue;
                    }

                    result = Some(match result {
                        Some((min_x, min_y, max_x, max_y)) => {
                            (min_x.min(x), min_y.min(y), max_x.max(x), max_y.max(y))
                        }
                        None => (x, y, x, y),
                    });
                }
            }

            result
        };

        let spacing = bounds(0..300, 0..58)
            .expect("spacing-adjusted text should render in the browser image");
        let scaled = bounds(0..300, 58..108)
            .expect("spacing-and-glyphs text should render in the browser image");

        assert!(
            spacing.2 - spacing.0 > 100,
            "textLength spacing should expand browser-rendered text: {spacing:?}"
        );
        assert!(
            scaled.2 - scaled.0 > 100,
            "textLength spacingAndGlyphs should expand browser-rendered text: {scaled:?}"
        );

        bounds(0..75, 108..165)
            .expect("first individually positioned tspan character should render");
        bounds(85..175, 108..165)
            .expect("second individually positioned tspan character should render");
        bounds(185..280, 108..165)
            .expect("third individually positioned tspan character should render");

        bounds(210..420, 165..240).expect("nested tspan coordinate override should render");
        bounds(0..420, 235..310).expect("per-character rotated text should render");

        let requests = server
            .join()
            .expect("SVG text length test HTTP server panicked");
        assert_eq!(requests.len(), 2);
        assert!(requests.contains(&"/index.html".to_owned()));
        assert!(requests.contains(&"/text-length.svg".to_owned()));
    }

    #[test]
    fn svg_vertical_writing_and_baselines_survive_browser_image_loading() {
        let svg = br##"
            <svg xmlns="http://www.w3.org/2000/svg"
                 width="400" height="320" viewBox="0 0 400 320">
                <text x="85" y="10" writing-mode="tb"
                      font-family="DejaVu Sans" font-size="24"
                      fill="#000000">VERTICAL</text>

                <text x="150" y="80" dominant-baseline="alphabetic"
                      font-family="DejaVu Sans" font-size="24"
                      fill="#000000">BASE</text>
                <text x="275" y="80" dominant-baseline="hanging"
                      font-family="DejaVu Sans" font-size="24"
                      fill="#000000">BASE</text>

                <text x="150" y="165" alignment-baseline="alphabetic"
                      font-family="DejaVu Sans" font-size="24"
                      fill="#000000">ALIGN</text>
                <text x="275" y="165" alignment-baseline="central"
                      font-family="DejaVu Sans" font-size="24"
                      fill="#000000">ALIGN</text>

                <text x="205" y="218" writing-mode="tb"
                      text-orientation="mixed"
                      font-family="DejaVu Sans" font-size="20"
                      fill="#000000">AB</text>
                <text x="255" y="218" writing-mode="tb"
                      text-orientation="upright"
                      font-family="DejaVu Sans" font-size="20"
                      fill="#000000">AB</text>
                <text x="305" y="218" writing-mode="tb"
                      glyph-orientation-vertical="90"
                      font-family="DejaVu Sans" font-size="20"
                      fill="#000000">AB</text>

                <text x="25" y="218" writing-mode="tb"
                      dominant-baseline="alphabetic"
                      font-family="DejaVu Sans" font-size="18"
                      fill="#000000">BASE</text>
                <text x="105" y="218" writing-mode="tb"
                      dominant-baseline="hanging"
                      font-family="DejaVu Sans" font-size="18"
                      fill="#000000">BASE</text>
            </svg>
        "##;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(8);
            let mut requests = Vec::new();

            while requests.len() < 2 && Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let request = read_request(&mut stream);
                        let request_path = request
                            .split_ascii_whitespace()
                            .nth(1)
                            .unwrap_or("")
                            .to_owned();

                        match request_path.as_str() {
                            "/index.html" => respond(
                                &mut stream,
                                "text/html; charset=utf-8",
                                r#"<!doctype html><html><body><img id="image" src="/vertical-text.svg"></body></html>"#,
                            ),
                            "/vertical-text.svg" => {
                                respond_bytes(&mut stream, "image/svg+xml", svg)
                            }
                            _ => respond(
                                &mut stream,
                                "text/plain; charset=utf-8",
                                "unexpected request",
                            ),
                        }

                        requests.push(request_path);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("SVG vertical text test HTTP server failed: {error}"),
                }
            }

            requests
        });

        let mut session = KatzBrowserSession::new().unwrap();
        session
            .navigate(&format!("http://{address}/index.html"))
            .unwrap();

        let image_node = {
            let document = session.runtime().unwrap().document();
            find_id(&document, document.root(), "image").expect("SVG image element should exist")
        };

        session
            .layout(LayoutOptions::new(420.0))
            .expect("initial vertical SVG page layout should succeed");

        let deadline = Instant::now() + Duration::from_secs(5);
        let report = loop {
            let report = session.process_async_image_completions();
            if report.completed > 0 {
                break report;
            }

            assert!(
                Instant::now() < deadline,
                "timed out waiting for vertical SVG image completion"
            );
            thread::sleep(Duration::from_millis(10));
        };

        assert_eq!(report.completed, 1);
        assert_eq!(report.loaded, 1);
        assert_eq!(report.failed, 0);
        assert!(report.errors.is_empty());
        assert!(report.reflowed);

        let reflowed = session
            .take_reflowed_layout()
            .expect("SVG completion should queue an updated layout");

        let (width, height) = reflowed
            .layout
            .boxes()
            .into_iter()
            .find(|layout_box| layout_box.node_id == image_node)
            .map(|layout_box| (layout_box.content_box.width, layout_box.content_box.height))
            .expect("reflowed layout should contain the SVG image");

        assert_eq!(width, 400.0);
        assert_eq!(height, 320.0);

        let images = session.images_for_render();
        let bitmap = images
            .get(&image_node.index())
            .expect("decoded vertical SVG bitmap should be exposed to rendering");

        assert_eq!((bitmap.width(), bitmap.height()), (400, 320));

        let bounds = |x_range: std::ops::Range<u32>, y_range: std::ops::Range<u32>| {
            let mut result: Option<(u32, u32, u32, u32)> = None;

            for y in y_range {
                for x in x_range.clone() {
                    let index = ((y * bitmap.width() + x) * 4) as usize;
                    if bitmap.rgba_bytes()[index + 3] == 0 {
                        continue;
                    }

                    result = Some(match result {
                        Some((min_x, min_y, max_x, max_y)) => {
                            (min_x.min(x), min_y.min(y), max_x.max(x), max_y.max(y))
                        }
                        None => (x, y, x, y),
                    });
                }
            }

            result
        };

        let vertical =
            bounds(50..135, 0..150).expect("vertical writing should render a column of glyphs");

        assert!(
            vertical.3 - vertical.1 > (vertical.2 - vertical.0) * 2,
            "browser-rendered vertical writing should occupy a tall, narrow region: {vertical:?}"
        );

        let region_pixels = |x_range: std::ops::Range<u32>, y_range: std::ops::Range<u32>| {
            let mut pixels = Vec::new();
            for y in y_range {
                for x in x_range.clone() {
                    let index = ((y * bitmap.width() + x) * 4) as usize;
                    pixels.extend_from_slice(&bitmap.rgba_bytes()[index..index + 4]);
                }
            }
            pixels
        };

        let mixed_pixels = region_pixels(195..245, 210..310);
        let upright_pixels = region_pixels(245..295, 210..310);
        let legacy_sideways_pixels = region_pixels(295..345, 210..310);

        assert_ne!(
            mixed_pixels, upright_pixels,
            "browser-loaded text-orientation should alter Latin glyph rendering"
        );
        assert_eq!(
            mixed_pixels, legacy_sideways_pixels,
            "legacy glyph-orientation-vertical=90 should alias sideways for Latin glyphs"
        );

        let vertical_alphabetic =
            bounds(0..80, 210..315).expect("vertical alphabetic baseline text should render");
        let vertical_hanging =
            bounds(80..180, 210..315).expect("vertical hanging baseline text should render");

        assert_ne!(
            vertical_alphabetic.0 as i32 - 25,
            vertical_hanging.0 as i32 - 105,
            "vertical dominant-baseline should shift along the inline axis"
        );

        let alphabetic_dominant =
            bounds(140..245, 35..110).expect("alphabetic dominant-baseline text should render");
        let hanging_dominant =
            bounds(260..370, 35..110).expect("hanging dominant-baseline text should render");
        let alphabetic_alignment =
            bounds(140..245, 120..205).expect("alphabetic alignment-baseline text should render");
        let central_alignment =
            bounds(260..370, 120..205).expect("central alignment-baseline text should render");

        assert_ne!(
            alphabetic_dominant.1, hanging_dominant.1,
            "dominant-baseline should affect browser-rendered glyph position: {alphabetic_dominant:?} vs {hanging_dominant:?}"
        );
        assert_ne!(
            alphabetic_alignment.1, central_alignment.1,
            "alignment-baseline should affect browser-rendered glyph position: {alphabetic_alignment:?} vs {central_alignment:?}"
        );

        let requests = server
            .join()
            .expect("SVG vertical text test HTTP server panicked");
        assert_eq!(requests.len(), 2);
        assert!(requests.contains(&"/index.html".to_owned()));
        assert!(requests.contains(&"/vertical-text.svg".to_owned()));
    }

    #[test]
    fn browser_fetches_decodes_and_exposes_svg_images_for_rendering() {
        let svg = br##"
            <svg xmlns="http://www.w3.org/2000/svg"
                 width="160" height="112" viewBox="0 0 160 112">
                <rect x="0" y="0" width="1" height="1" fill="#ff0000"/>
                <rect x="1" y="0" width="1" height="1"
                      fill="#0000ff" fill-opacity="0.5"/>
                <text x="4" y="24" font-family="DejaVu Sans"
                      font-size="20" font-weight="normal"
                      font-style="normal" fill="#ffffff">Katz</text>
                <text x="4" y="50" font-family="DejaVu Sans"
                      font-size="20" font-weight="bold"
                      font-style="normal" fill="#ffffff">Katz</text>
                <text x="4" y="76" font-family="DejaVu Sans"
                      font-size="20" font-weight="normal"
                      font-style="italic" fill="#ffffff">Katz</text>
                <text x="4" y="102" font-family="DejaVu Sans"
                      font-size="20" font-weight="bold"
                      font-style="italic" fill="#ffffff">Katz</text>
            </svg>
        "##;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(8);
            let mut requests = Vec::new();

            while requests.len() < 2 && Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let request = read_request(&mut stream);
                        let request_path = request
                            .split_ascii_whitespace()
                            .nth(1)
                            .unwrap_or("")
                            .to_owned();

                        match request_path.as_str() {
                            "/index.html" => respond(
                                &mut stream,
                                "text/html; charset=utf-8",
                                r#"<!doctype html><html><body><img id="image" src="/tiny.svg"></body></html>"#,
                            ),
                            "/tiny.svg" => respond_bytes(&mut stream, "image/svg+xml", svg),
                            _ => respond(
                                &mut stream,
                                "text/plain; charset=utf-8",
                                "unexpected request",
                            ),
                        }

                        requests.push(request_path);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("Test HTTP server failed: {error}"),
                }
            }

            requests
        });

        let mut session = KatzBrowserSession::new().unwrap();
        session
            .navigate(&format!("http://{address}/index.html"))
            .unwrap();

        let image_node = {
            let document = session.runtime().unwrap().document();
            find_id(&document, document.root(), "image").expect("SVG image element should exist")
        };

        session
            .layout(LayoutOptions::new(200.0))
            .expect("initial SVG page layout should succeed");

        let deadline = Instant::now() + Duration::from_secs(5);
        let report = loop {
            let report = session.process_async_image_completions();
            if report.completed > 0 {
                break report;
            }

            assert!(
                Instant::now() < deadline,
                "timed out waiting for SVG image completion"
            );
            thread::sleep(Duration::from_millis(10));
        };

        assert_eq!(report.completed, 1);
        assert_eq!(report.loaded, 1);
        assert_eq!(report.failed, 0);
        assert!(report.errors.is_empty());
        assert!(report.reflowed);

        let reflowed = session
            .take_reflowed_layout()
            .expect("SVG completion should queue an updated layout");

        let (width, height) = reflowed
            .layout
            .boxes()
            .into_iter()
            .find(|layout_box| layout_box.node_id == image_node)
            .map(|layout_box| (layout_box.content_box.width, layout_box.content_box.height))
            .expect("reflowed layout should contain the SVG image");

        assert_eq!(width, 160.0);
        assert_eq!(height, 112.0);

        let images = session.images_for_render();
        let bitmap = images
            .get(&image_node.index())
            .expect("decoded SVG bitmap should be exposed to rendering");

        assert_eq!((bitmap.width(), bitmap.height()), (160, 112));
        assert_eq!(bitmap.pixel_at(0, 0), Some([255, 0, 0, 255]));
        assert_eq!(bitmap.pixel_at(1, 0), Some([0, 0, 255, 128]));

        let glyph_region = |top: u32, bottom: u32| {
            let mut pixels = Vec::new();
            for y in top..bottom {
                let start = ((y * 160 + 3) * 4) as usize;
                let end = ((y * 160 + 130) * 4) as usize;
                pixels.extend_from_slice(&bitmap.rgba_bytes()[start..end]);
            }
            pixels
        };

        let regular = glyph_region(0, 27);
        let bold = glyph_region(27, 53);
        let italic = glyph_region(53, 79);
        let bold_italic = glyph_region(79, 106);

        for (name, pixels) in [
            ("regular", &regular),
            ("bold", &bold),
            ("italic", &italic),
            ("bold italic", &bold_italic),
        ] {
            let visible = pixels.chunks_exact(4).filter(|pixel| pixel[3] > 0).count();

            assert!(
                visible > 40,
                "browser SVG {name} text should have visible glyph pixels, got {visible}"
            );
        }

        assert_ne!(regular, bold, "browser should render a distinct bold face");
        assert_ne!(
            regular, italic,
            "browser should render a distinct italic face"
        );
        assert_ne!(
            bold, bold_italic,
            "browser should render bold italic distinctly"
        );
        assert_ne!(
            italic, bold_italic,
            "browser should render italic variants distinctly"
        );

        let requests = server.join().expect("SVG test HTTP server panicked");
        assert_eq!(requests.len(), 2);
        assert!(requests.contains(&"/index.html".to_owned()));
        assert!(requests.contains(&"/tiny.svg".to_owned()));
    }

    #[test]
    fn browser_fetches_decodes_and_exposes_webp_images_for_rendering() {
        use image::{ExtendedColorType, ImageEncoder};

        let mut webp = Vec::new();
        image::codecs::webp::WebPEncoder::new_lossless(&mut webp)
            .write_image(&[12, 34, 56, 128], 1, 1, ExtendedColorType::Rgba8)
            .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(8);
            let mut requests = Vec::new();

            while requests.len() < 2 && Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let request = read_request(&mut stream);
                        let request_path = request
                            .split_ascii_whitespace()
                            .nth(1)
                            .unwrap_or("")
                            .to_owned();

                        match request_path.as_str() {
                            "/index.html" => respond(
                                &mut stream,
                                "text/html; charset=utf-8",
                                r#"<!doctype html><html><body><img id="image" src="/tiny.webp"></body></html>"#,
                            ),
                            "/tiny.webp" => respond_bytes(&mut stream, "image/webp", &webp),
                            _ => respond(
                                &mut stream,
                                "text/plain; charset=utf-8",
                                "unexpected request",
                            ),
                        }

                        requests.push(request_path);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("Test HTTP server failed: {error}"),
                }
            }

            requests
        });

        let mut session = KatzBrowserSession::new().unwrap();
        session
            .navigate(&format!("http://{address}/index.html"))
            .unwrap();

        let image_node = {
            let document = session.runtime().unwrap().document();
            find_id(&document, document.root(), "image").expect("WebP image element should exist")
        };

        session
            .layout(LayoutOptions::new(200.0))
            .expect("initial WebP page layout should succeed");

        let deadline = Instant::now() + Duration::from_secs(5);
        let report = loop {
            let report = session.process_async_image_completions();
            if report.completed > 0 {
                break report;
            }

            assert!(
                Instant::now() < deadline,
                "timed out waiting for WebP image completion"
            );
            thread::sleep(Duration::from_millis(10));
        };

        assert_eq!(report.completed, 1);
        assert_eq!(report.loaded, 1);
        assert_eq!(report.failed, 0);
        assert!(report.errors.is_empty());
        assert!(report.reflowed);

        let reflowed = session
            .take_reflowed_layout()
            .expect("WebP completion should queue an updated layout");

        let (width, height) = reflowed
            .layout
            .boxes()
            .into_iter()
            .find(|layout_box| layout_box.node_id == image_node)
            .map(|layout_box| (layout_box.content_box.width, layout_box.content_box.height))
            .expect("reflowed layout should contain the WebP image");

        assert_eq!(width, 1.0);
        assert_eq!(height, 1.0);

        let images = session.images_for_render();
        let bitmap = images
            .get(&image_node.index())
            .expect("decoded WebP bitmap should be exposed to rendering");

        assert_eq!((bitmap.width(), bitmap.height()), (1, 1));
        assert_eq!(bitmap.pixel_at(0, 0), Some([12, 34, 56, 128]));

        let requests = server.join().expect("WebP test HTTP server panicked");
        assert_eq!(requests.len(), 2);
        assert!(requests.contains(&"/index.html".to_owned()));
        assert!(requests.contains(&"/tiny.webp".to_owned()));
    }

    #[test]
    fn browser_fetches_decodes_and_exposes_detached_javascript_images() {
        let png: &[u8] = &[
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 2, 0, 0, 0, 1,
            8, 6, 0, 0, 0, 244, 34, 127, 138, 0, 0, 0, 14, 73, 68, 65, 84, 120, 156, 99, 248, 207,
            192, 0, 66, 255, 1, 15, 249, 3, 253, 133, 17, 153, 118, 0, 0, 0, 0, 73, 69, 78, 68,
            174, 66, 96, 130,
        ];

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(8);
            let mut requests = Vec::new();

            while requests.len() < 3 && Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let request = read_request(&mut stream);
                        let request_path = request
                            .split_ascii_whitespace()
                            .nth(1)
                            .unwrap_or("")
                            .to_owned();

                        match request_path.as_str() {
                            "/index.html" => respond(
                                &mut stream,
                                "text/html; charset=utf-8",
                                "<!doctype html><html><body><p>Detached image test</p></body></html>",
                            ),
                            "/tiny.png" => respond_bytes(&mut stream, "image/png", png),
                            "/broken.png" => {
                                respond(&mut stream, "text/plain; charset=utf-8", "not an image")
                            }
                            _ => respond(
                                &mut stream,
                                "text/plain; charset=utf-8",
                                "unexpected request",
                            ),
                        }

                        requests.push(request_path);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("Test HTTP server failed: {error}"),
                }
            }

            requests
        });

        let mut session = KatzBrowserSession::new().unwrap();
        session
            .navigate(&format!("http://{address}/index.html"))
            .unwrap();

        // Both Image objects deliberately remain detached from the document.
        session
            .evaluate(
                "window.imageLoadEvents = 0; \
                 window.imageOnloadEvents = 0; \
                 window.imageErrorEvents = 0; \
                 window.imageOnerrorEvents = 0; \
                 window.detachedImage = new Image(2, 1); \
                 window.detachedImage.addEventListener('load', function() { \
                     window.imageLoadEvents = window.imageLoadEvents + 1; \
                 }); \
                 window.detachedImage.onload = function() { \
                     window.imageOnloadEvents = window.imageOnloadEvents + 1; \
                 }; \
                 window.failedImage = new Image(); \
                 window.failedImage.addEventListener('error', function() { \
                     window.imageErrorEvents = window.imageErrorEvents + 1; \
                 }); \
                 window.failedImage.onerror = function() { \
                     window.imageOnerrorEvents = window.imageOnerrorEvents + 1; \
                 }; \
                 window.detachedImage.src = '/tiny.png'; \
                 window.failedImage.src = '/broken.png';",
            )
            .unwrap();

        let (image_node, failed_image_node) = {
            let candidates = session
                .runtime()
                .unwrap()
                .image_resource_candidates()
                .expect("live detached images should be discoverable");

            assert_eq!(candidates.len(), 2);

            let loaded = candidates
                .iter()
                .find(|(_, src, _)| src == "/tiny.png")
                .map(|(id, _, _)| *id)
                .expect("successful image should be discovered");

            let failed = candidates
                .iter()
                .find(|(_, src, _)| src == "/broken.png")
                .map(|(id, _, _)| *id)
                .expect("failing image should be discovered");

            (loaded, failed)
        };

        assert_eq!(
            session
                .evaluate(
                    "window.detachedImage.naturalWidth === 0 && \
                     window.detachedImage.naturalHeight === 0 && \
                     window.failedImage.naturalWidth === 0 && \
                     window.failedImage.naturalHeight === 0",
                )
                .unwrap(),
            JsValue::Boolean(true),
        );

        session
            .layout(LayoutOptions::new(200.0))
            .expect("page layout should schedule the detached images");

        assert!(
            session.images_for_render().is_empty(),
            "images should not be exposed before their downloads complete"
        );

        // Wait for both independent requests; workers may finish in either order.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut completed = 0;
        let mut loaded = 0;
        let mut failed = 0;
        let mut errors = Vec::new();

        while completed < 2 {
            let next = session.process_async_image_completions();
            completed += next.completed;
            loaded += next.loaded;
            failed += next.failed;
            errors.extend(next.errors);

            if completed < 2 {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for detached image completions"
                );
                thread::sleep(Duration::from_millis(10));
            }
        }

        assert_eq!(completed, 2);
        assert_eq!(loaded, 1);
        assert_eq!(failed, 1);
        assert!(
            errors
                .iter()
                .any(|error| error.contains("unsupported image Content-Type")),
            "expected the invalid image response to be rejected: {errors:?}"
        );

        let images = session.images_for_render();
        let bitmap = images
            .get(&image_node.index())
            .expect("decoded detached image should be exposed to rendering");

        assert_eq!((bitmap.width(), bitmap.height()), (2, 1));
        assert_eq!(bitmap.pixel_at(0, 0), Some([255, 0, 0, 255]));
        assert_eq!(bitmap.pixel_at(1, 0), Some([0, 0, 255, 255]));
        assert!(
            !images.contains_key(&failed_image_node.index()),
            "failed image must not be exposed as a decoded bitmap"
        );

        assert_eq!(
            session
                .evaluate(
                    "window.detachedImage.naturalWidth === 2 && \
                     window.detachedImage.naturalHeight === 1 && \
                     window.failedImage.naturalWidth === 0 && \
                     window.failedImage.naturalHeight === 0 && \
                     window.imageLoadEvents === 1 && \
                     window.imageOnloadEvents === 1 && \
                     window.imageErrorEvents === 1 && \
                     window.imageOnerrorEvents === 1",
                )
                .unwrap(),
            JsValue::Boolean(true),
            "intrinsic dimensions and both event-listener styles should be updated",
        );

        // A subsequent layout/cache hit and another completion poll must not
        // dispatch duplicate lifecycle events.
        session
            .layout(LayoutOptions::new(200.0))
            .expect("repeated layout should remain valid");

        let repeated = session.process_async_image_completions();
        assert_eq!(repeated.completed, 0);

        assert_eq!(
            session
                .evaluate(
                    "window.imageLoadEvents === 1 && \
                     window.imageOnloadEvents === 1 && \
                     window.imageErrorEvents === 1 && \
                     window.imageOnerrorEvents === 1",
                )
                .unwrap(),
            JsValue::Boolean(true),
            "cached resources must not dispatch duplicate image events",
        );

        let requests = server
            .join()
            .expect("detached image test HTTP server panicked");
        assert_eq!(requests.len(), 3);
        assert!(requests.contains(&"/index.html".to_owned()));
        assert!(requests.contains(&"/tiny.png".to_owned()));
        assert!(requests.contains(&"/broken.png".to_owned()));
    }

    #[test]
    fn browser_fetches_decodes_and_exposes_images_for_rendering() {
        // A valid 2x1 RGBA PNG: one opaque red pixel followed by one opaque blue pixel.
        let png: &[u8] = &[
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 2, 0, 0, 0, 1,
            8, 6, 0, 0, 0, 244, 34, 127, 138, 0, 0, 0, 14, 73, 68, 65, 84, 120, 156, 99, 248, 207,
            192, 0, 66, 255, 1, 15, 249, 3, 253, 133, 17, 153, 118, 0, 0, 0, 0, 73, 69, 78, 68,
            174, 66, 96, 130,
        ];

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(8);
            let mut requests = Vec::new();

            while requests.len() < 2 && Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let request = read_request(&mut stream);
                        let request_path = request
                            .split_ascii_whitespace()
                            .nth(1)
                            .unwrap_or("")
                            .to_owned();

                        match request_path.as_str() {
                            "/index.html" => respond(
                                &mut stream,
                                "text/html; charset=utf-8",
                                r#"<!doctype html><html><body><img id="image" src="/tiny.png"></body></html>"#,
                            ),
                            "/tiny.png" => respond_bytes(&mut stream, "image/png", png),
                            _ => respond(
                                &mut stream,
                                "text/plain; charset=utf-8",
                                "unexpected request",
                            ),
                        }

                        requests.push(request_path);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("Test HTTP server failed: {error}"),
                }
            }

            requests
        });

        let mut session = KatzBrowserSession::new().unwrap();
        session
            .navigate(&format!("http://{address}/index.html"))
            .unwrap();

        let image_node = {
            let document = session.runtime().unwrap().document();
            find_id(&document, document.root(), "image").expect("image element should exist")
        };

        let (initial_layout, _) = session
            .layout(LayoutOptions::new(200.0))
            .expect("initial page layout should succeed");

        let (initial_image_width, initial_image_height) = initial_layout
            .boxes()
            .into_iter()
            .find(|layout_box| layout_box.node_id == image_node)
            .map(|layout_box| (layout_box.content_box.width, layout_box.content_box.height))
            .expect("initial layout should contain the image");

        assert_eq!(initial_image_width, 300.0);
        assert_eq!(initial_image_height, 150.0);
        assert!(session.images_for_render().is_empty());

        let deadline = Instant::now() + Duration::from_secs(5);
        let image_report = loop {
            let report = session.process_async_image_completions();
            if report.completed > 0 {
                break report;
            }

            assert!(
                Instant::now() < deadline,
                "timed out waiting for the image resource completion"
            );
            thread::sleep(Duration::from_millis(10));
        };

        assert_eq!(image_report.completed, 1);
        assert_eq!(image_report.loaded, 1, "image completion report: {image_report:?}");
        assert_eq!(image_report.failed, 0);
        assert!(image_report.errors.is_empty());
        assert!(
            image_report.reflowed,
            "a loaded image should trigger reflow"
        );

        let reflowed = session
            .take_reflowed_layout()
            .expect("image completion should queue an updated layout");

        let (decoded_image_width, decoded_image_height) = reflowed
            .layout
            .boxes()
            .into_iter()
            .find(|layout_box| layout_box.node_id == image_node)
            .map(|layout_box| (layout_box.content_box.width, layout_box.content_box.height))
            .expect("reflowed layout should contain the image");

        assert_eq!(decoded_image_width, 2.0);
        assert_eq!(decoded_image_height, 1.0);

        let images = session.images_for_render();
        assert_eq!(
            images.len(),
            1,
            "one decoded image should be exposed to rendering"
        );

        let bitmap = images
            .get(&image_node.index())
            .expect("decoded bitmap should be keyed by its DOM node");

        assert_eq!(bitmap.width(), 2);
        assert_eq!(bitmap.height(), 1);
        assert_eq!(bitmap.pixel_at(0, 0), Some([255, 0, 0, 255]));
        assert_eq!(bitmap.pixel_at(1, 0), Some([0, 0, 255, 255]));

        let requests = server.join().expect("image test HTTP server panicked");
        assert_eq!(requests.len(), 2);
        assert!(requests.contains(&"/index.html".to_owned()));
        assert!(requests.contains(&"/tiny.png".to_owned()));
    }

    #[test]
    fn fetches_external_stylesheet_and_preserves_cascade_order() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut served = 0;

            while served < 2 && Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let request = read_request(&mut stream);

                        if request.starts_with("GET /theme.css ") {
                            respond(
                                &mut stream,
                                "text/css; charset=utf-8",
                                "#target { display: none; visibility: hidden; }",
                            );
                        } else {
                            respond(
                                &mut stream,
                                "text/html; charset=utf-8",
                                "<!doctype html><html><head><link rel=\"stylesheet\" href=\"/theme.css\"><style>#target { display: block; }</style></head><body><p id=\"target\">external css works</p></body></html>",
                            );
                        }

                        served += 1;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("Test HTTP server failed: {error}"),
                }
            }

            served
        });

        let mut session = KatzBrowserSession::new().unwrap();
        session
            .navigate(&format!("http://{address}/index.html"))
            .unwrap();

        let (styles, report) = session.computed_styles().unwrap();
        let served = server.join().unwrap();

        assert_eq!(served, 2, "expected document and stylesheet requests");
        assert_eq!(report.discovered, 1);
        assert_eq!(report.loaded, 1);
        assert_eq!(report.skipped, 0);
        assert!(report.errors.is_empty());

        let document = session.runtime().unwrap().document();
        let target = find_id(&document, document.root(), "target").unwrap();
        let computed = styles.get(target).unwrap();

        assert_eq!(computed.display(), Some("block"));
        assert_eq!(computed.visibility(), "hidden");
    }

    #[test]
    fn computed_style_resolves_external_css_during_parser_execution_and_refreshes_dom_changes() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(8);
            let mut requests = Vec::new();

            while requests.len() < 3 && Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let request = read_request(&mut stream);
                        let request_path = request
                            .split_ascii_whitespace()
                            .nth(1)
                            .unwrap_or("")
                            .to_owned();

                        match request_path.as_str() {
                            "/index.html" => respond(
                                &mut stream,
                                "text/html; charset=utf-8",
                                r#"<!doctype html>
                                <html><head>
                                    <link rel="stylesheet" href="/theme.css">
                                </head><body>
                                    <p id="target">Computed style test</p>
                                    <script>
                                        var target = document.getElementById("target");
                                        target.setAttribute(
                                            "data-parser-color",
                                            getComputedStyle(target).color
                                        );
                                    </script>
                                </body></html>"#,
                            ),
                            "/theme.css" => respond(
                                &mut stream,
                                "text/css; charset=utf-8",
                                "#target { color: red; background-color: blue; } @media (min-width: 700px) { #target { background-color: red; } }",
                            ),
                            _ => respond(
                                &mut stream,
                                "text/plain; charset=utf-8",
                                "unexpected request",
                            ),
                        }

                        requests.push(request_path);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("Test HTTP server failed: {error}"),
                }
            }

            requests
        });

        let mut session = KatzBrowserSession::new().unwrap();
        session
            .navigate(&format!("http://{address}/index.html"))
            .unwrap();

        let parser_color = session
            .evaluate(r#"document.getElementById("target").getAttribute("data-parser-color")"#)
            .unwrap();

        assert_eq!(parser_color, JsValue::String("red".to_owned()));

        let initial_style = session
            .evaluate(r#"getComputedStyle(document.getElementById("target")).backgroundColor"#)
            .unwrap();

        assert_eq!(initial_style, JsValue::String("blue".to_owned()));

        session
            .layout(LayoutOptions::new(800.0))
            .expect("layout should publish the current CSS viewport width");

        let responsive_background = session
            .evaluate(r#"getComputedStyle(document.getElementById("target")).backgroundColor"#)
            .unwrap();
        assert_eq!(responsive_background, JsValue::String("red".to_owned()));

        let updated_style = session
            .evaluate(
                r#"
                var target = document.getElementById("target");
                target.style.color = "green";
                getComputedStyle(target).getPropertyValue("color");
                "#,
            )
            .unwrap();

        assert_eq!(updated_style, JsValue::String("green".to_owned()));

        let requests = server.join().unwrap();
        assert_eq!(
            requests,
            vec![
                "/index.html".to_owned(),
                "/theme.css".to_owned(),
                "/theme.css".to_owned(),
            ],
            "parser-time computed style reuses its cached sheet; explicit layout fetches its style snapshot"
        );
    }

    #[test]
    fn browser_defers_offscreen_fonts_until_scrolled_into_prefetch_range() {
        use std::path::Path;

        let candidates = [
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/usr/share/fonts/truetype/liberation2/LiberationSans-Regular.ttf",
            "/usr/share/fonts/truetype/ubuntu/Ubuntu-R.ttf",
        ];

        let Some(font_path) = candidates
            .iter()
            .copied()
            .find(|candidate| Path::new(candidate).exists())
        else {
            eprintln!("No installed test font; skipping viewport font assertions.");
            return;
        };

        let font_bytes = std::fs::read(font_path).expect("test font should be readable");
        let filler = "spacer ".repeat(400);
        let html = format!(
            r#"<!doctype html><html><head>
                <link rel="stylesheet" href="/assets/css/site.css">
            </head><body>
                <p id="top-target">top</p>
                <p id="spacer">{filler}</p>
                <p id="far-target">far</p>
                <p id="hidden-target" style="display: none; font-family: 'Hidden Remote'">hidden</p>
            </body></html>"#
        );

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(8);
            let mut requests = Vec::new();

            while requests.len() < 6 && Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let request = read_request(&mut stream);
                        let request_path = request
                            .split_ascii_whitespace()
                            .nth(1)
                            .unwrap_or("")
                            .to_owned();

                        match request_path.as_str() {
                            "/pages/index.html" => {
                                respond(&mut stream, "text/html; charset=utf-8", &html)
                            }
                            "/assets/css/site.css" => respond(
                                &mut stream,
                                "text/css; charset=utf-8",
                                r#"
                                    @font-face {
                                        font-family: "Top Remote";
                                        src: url("../fonts/top.ttf") format("truetype");
                                        font-weight: 400;
                                        font-style: normal;
                                    }
                                    @font-face {
                                        font-family: "Far Remote";
                                        src: url("../fonts/far.ttf") format("truetype");
                                        font-weight: 400;
                                        font-style: normal;
                                    }
                                    @font-face {
                                        font-family: "Unused Remote";
                                        src: url("../fonts/unused.ttf") format("truetype");
                                        font-weight: 400;
                                        font-style: normal;
                                    }
                                    @font-face {
                                        font-family: "Hidden Remote";
                                        src: url("../fonts/hidden.ttf") format("truetype");
                                        font-weight: 400;
                                        font-style: normal;
                                    }
                                    #top-target { font-family: "Top Remote"; }
                                    #far-target { font-family: "Far Remote"; }
                                "#,
                            ),
                            "/assets/fonts/top.ttf" | "/assets/fonts/far.ttf" => {
                                respond_bytes(&mut stream, "font/ttf", &font_bytes)
                            }
                            _ => respond(
                                &mut stream,
                                "text/plain; charset=utf-8",
                                "unexpected request",
                            ),
                        }

                        requests.push(request_path);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("Viewport font test HTTP server failed: {error}"),
                }
            }

            requests
        });

        let mut session = KatzBrowserSession::new().unwrap();
        session
            .navigate(&format!("http://{address}/pages/index.html"))
            .unwrap();

        let initial_options = LayoutOptions::new(400.0).with_viewport_height(100.0);
        let (_initial_layout, initial_report) = session.layout(initial_options).unwrap();
        assert_eq!(initial_report.fonts.discovered, 4);
        assert_eq!(initial_report.fonts.pending, 1);
        assert_eq!(initial_report.fonts.unused, 3);

        let wait_for_font = |session: &mut KatzBrowserSession| {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let completion = session.process_async_font_completions();
                if completion.completed > 0 {
                    assert_eq!(completion.failed, 0);
                    return;
                }
                assert!(
                    Instant::now() < deadline,
                    "the expected asynchronous font response did not complete"
                );
                thread::sleep(Duration::from_millis(5));
            }
        };

        wait_for_font(&mut session);

        let (top_layout, top_report) = session.layout(initial_options).unwrap();
        assert_eq!(top_report.fonts.cache_hits, 1);
        assert_eq!(top_report.fonts.pending, 0);
        assert_eq!(top_report.fonts.unused, 3);

        let far_y = {
            let document = session.runtime().unwrap().document();
            let far_element = find_id(&document, document.root(), "far-target").unwrap();
            let far_text = document.get(far_element).unwrap().children()[0];

            top_layout
                .fragments()
                .iter()
                .find(|fragment| fragment.node_id == far_text && fragment.text == "far")
                .expect("far text should have a layout fragment")
                .rect
                .y
        };
        assert!(
            far_y > 200.0,
            "far target should begin outside the initial viewport prefetch region; y={far_y}"
        );

        let scroll_y = (far_y - 50.0)
            .max(0.0)
            .min((top_layout.document_height - 100.0).max(0.0));
        let scrolled_options = LayoutOptions::new(400.0)
            .with_viewport_height(100.0)
            .with_scroll_offset(scroll_y);
        let (scrolled_pending_layout, scrolled_pending_report) =
            session.layout(scrolled_options).unwrap();
        assert!((scrolled_pending_layout.viewport.y - scroll_y).abs() < 0.01);
        assert_eq!(scrolled_pending_report.fonts.pending, 1);
        assert_eq!(scrolled_pending_report.fonts.unused, 3);

        wait_for_font(&mut session);

        let reflowed = session
            .take_reflowed_layout()
            .expect("font completion should automatically rebuild the scrolled layout");
        let scrolled_layout = reflowed.layout;
        let scrolled_report = reflowed.report;

        assert!((scrolled_layout.viewport.y - scroll_y).abs() < 0.01);
        assert_eq!(
            scrolled_report.fonts.cache_hits, 1,
            "unexpected stylesheet/font state during automatic reflow: {:#?}",
            scrolled_report
        );
        assert_eq!(scrolled_report.fonts.pending, 0);
        assert_eq!(scrolled_report.fonts.unused, 3);

        let requests = server.join().expect("viewport font HTTP server panicked");
        assert_eq!(
            requests,
            vec![
                "/pages/index.html",
                "/assets/css/site.css",
                "/assets/fonts/top.ttf",
                "/assets/css/site.css",
                "/assets/css/site.css",
                "/assets/fonts/far.ttf",
            ],
            "the far font should only be requested after scrolling near its text"
        );
    }

    #[test]
    fn browser_loads_css_font_relative_to_external_stylesheet_and_uses_it() {
        use std::path::Path;

        let candidates = [
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/usr/share/fonts/truetype/liberation2/LiberationSans-Regular.ttf",
            "/usr/share/fonts/truetype/ubuntu/Ubuntu-R.ttf",
        ];

        let Some(font_path) = candidates
            .iter()
            .copied()
            .find(|candidate| Path::new(candidate).exists())
        else {
            eprintln!("No installed test font; skipping browser font assertions.");
            return;
        };

        let font_bytes = std::fs::read(font_path).expect("test font should be readable");
        let reference_font =
            FontFace::from_bytes(font_bytes.clone()).expect("test font should parse");

        let expected_width = reference_font.glyph_advance_px('i', 16.0).unwrap()
            + reference_font.glyph_advance_px('W', 16.0).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(8);
            let mut requests = Vec::new();

            while requests.len() < 3 && Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let request = read_request(&mut stream);
                        let request_path = request
                            .split_ascii_whitespace()
                            .nth(1)
                            .unwrap_or("")
                            .to_owned();

                        match request_path.as_str() {
                            "/pages/index.html" => respond(
                                &mut stream,
                                "text/html; charset=utf-8",
                                r#"<!doctype html>
                                    <html><head>
                                        <link rel="stylesheet" href="/assets/css/site.css">
                                    </head><body>
                                        <p id="font-target">iW</p>
                                        <p id="hidden-font-target" style="display: none; font-family: 'Hidden Remote'">hidden</p>
                                    </body></html>"#,
                            ),
                            "/assets/css/site.css" => respond(
                                &mut stream,
                                "text/css; charset=utf-8",
                                r#"
                                    @font-face {
                                        font-family: "Katz Remote";
                                        src: url("../fonts/katz-test.ttf") format("truetype");
                                        font-weight: 400;
                                        font-style: normal;
                                    }
                                    @font-face {
                                        font-family: "Katz Remote";
                                        src: url("../fonts/katz-test.ttf") format("truetype");
                                        font-weight: 700;
                                        font-style: normal;
                                    }
                                    @font-face {
                                        font-family: "Unused Remote";
                                        src: url("../fonts/unused.ttf") format("truetype");
                                        font-weight: 400;
                                        font-style: normal;
                                    }
                                    @font-face {
                                        font-family: "Hidden Remote";
                                        src: url("../fonts/hidden.ttf") format("truetype");
                                        font-weight: 400;
                                        font-style: normal;
                                    }
                                    #font-target {
                                        font-family: "Katz Remote";
                                        font-size: 16px;
                                        font-weight: 400;
                                    }
                                "#,
                            ),
                            "/assets/fonts/katz-test.ttf" => {
                                respond_bytes(&mut stream, "font/ttf", &font_bytes)
                            }
                            _ => respond(
                                &mut stream,
                                "text/plain; charset=utf-8",
                                "unexpected request",
                            ),
                        }

                        requests.push(request_path);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("Font test HTTP server failed: {error}"),
                }
            }

            requests
        });

        let mut session = KatzBrowserSession::new().unwrap();
        session
            .navigate(&format!("http://{address}/pages/index.html"))
            .unwrap();

        let (_pending_layout, pending_report) = session.layout(LayoutOptions::new(400.0)).unwrap();

        assert_eq!(pending_report.fonts.discovered, 4);
        assert_eq!(pending_report.fonts.loaded, 0);
        assert_eq!(pending_report.fonts.pending, 2);
        assert_eq!(pending_report.fonts.unused, 2);
        assert_eq!(pending_report.fonts.skipped, 0);
        assert!(pending_report.fonts.errors.is_empty());

        let completion_deadline = Instant::now() + Duration::from_secs(5);
        let completion_report = loop {
            let completion = session.process_async_font_completions();
            if completion.completed > 0 {
                break completion;
            }

            assert!(
                Instant::now() < completion_deadline,
                "the asynchronous font response did not complete"
            );
            thread::sleep(Duration::from_millis(5));
        };

        assert_eq!(completion_report.completed, 1);
        assert_eq!(completion_report.loaded, 1);
        assert_eq!(completion_report.failed, 0);
        assert!(completion_report.errors.is_empty());
        assert!(
            completion_report.reflowed,
            "font completion should rebuild the last layout"
        );
        assert!(completion_report.reflow_errors.is_empty());

        let reflowed = session
            .take_reflowed_layout()
            .expect("font completion should expose its replacement layout");
        assert!(
            session.take_reflowed_layout().is_none(),
            "replacement layouts should be taken only once"
        );

        let layout = reflowed.layout;
        let report = reflowed.report;

        assert_eq!(report.discovered, 1, "one stylesheet should be discovered");
        assert_eq!(report.loaded, 1, "the stylesheet should load");
        assert_eq!(report.skipped, 0);
        assert!(report.errors.is_empty());

        assert_eq!(report.fonts.discovered, 4);
        assert_eq!(
            report.fonts.loaded, 2,
            "both matching faces should be available"
        );
        assert_eq!(report.fonts.cache_hits, 2);
        assert_eq!(report.fonts.pending, 0);
        assert_eq!(report.fonts.unused, 2);
        assert_eq!(report.fonts.skipped, 0);
        assert!(report.fonts.errors.is_empty());

        let document = session.runtime().unwrap().document();
        let paragraph = find_id(&document, document.root(), "font-target").unwrap();
        let text_id = document.get(paragraph).unwrap().children()[0];

        let fragment = layout
            .fragments()
            .iter()
            .find(|fragment| fragment.node_id == text_id && fragment.text == "iW")
            .expect("font target text should have a layout fragment");

        assert!(
            (fragment.rect.width - expected_width).abs() < 0.01,
            "CSS font should determine glyph advances: expected {expected_width}, got {}",
            fragment.rect.width
        );

        let requests = server.join().expect("font test HTTP server panicked");
        assert_eq!(
            requests,
            vec![
                "/pages/index.html",
                "/assets/css/site.css",
                "/assets/fonts/katz-test.ttf",
            ],
            "the stylesheet is fetched once, and the cached font is not requested again"
        );
    }

    #[test]
    fn linked_stylesheets_respect_screen_and_print_media_contexts() {
        use katz_css::MediaType;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut requests = Vec::new();

            while requests.len() < 2 && Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let request = read_request(&mut stream);
                        let request_path = request
                            .split_ascii_whitespace()
                            .nth(1)
                            .unwrap_or("")
                            .to_owned();

                        match request_path.as_str() {
                            "/index.html" => respond(
                                &mut stream,
                                "text/html; charset=utf-8",
                                "<!doctype html><html><head><link rel=\"stylesheet\" media=\"print\" href=\"/print.css\"><style>#target { display: block; }</style></head><body><p id=\"target\">media filtering works</p></body></html>",
                            ),
                            "/print.css" => respond(
                                &mut stream,
                                "text/css; charset=utf-8",
                                "#target { display: none; visibility: hidden; }",
                            ),
                            _ => respond(
                                &mut stream,
                                "text/plain; charset=utf-8",
                                "unexpected request",
                            ),
                        }

                        requests.push(request_path);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("Test HTTP server failed: {error}"),
                }
            }

            requests
        });

        let mut session = KatzBrowserSession::new().unwrap();
        session
            .navigate(&format!("http://{address}/index.html"))
            .unwrap();

        let screen_context = MediaContext {
            media_type: MediaType::Screen,
            viewport_width_px: Some(1280),
        };

        let (screen_styles, screen_report) =
            session.computed_styles_for_media(screen_context).unwrap();

        assert_eq!(screen_report.discovered, 0);
        assert_eq!(screen_report.loaded, 0);
        assert_eq!(screen_report.skipped, 0);
        assert!(screen_report.errors.is_empty());

        let document = session.runtime().unwrap().document();
        let target = find_id(&document, document.root(), "target").unwrap();
        let screen_style = screen_styles.get(target).unwrap();

        assert_eq!(screen_style.display(), Some("block"));
        assert_eq!(screen_style.visibility(), "visible");

        let print_context = MediaContext {
            media_type: MediaType::Print,
            viewport_width_px: Some(1280),
        };

        let (print_styles, print_report) =
            session.computed_styles_for_media(print_context).unwrap();

        assert_eq!(print_report.discovered, 1);
        assert_eq!(print_report.loaded, 1);
        assert_eq!(print_report.skipped, 0);
        assert!(print_report.errors.is_empty());

        let print_style = print_styles.get(target).unwrap();

        // The embedded rule follows the link and therefore wins for display.
        assert_eq!(print_style.display(), Some("block"));

        // The print-only external sheet must still contribute visibility.
        assert_eq!(print_style.visibility(), "hidden");

        let requests = server.join().expect("HTTP test server panicked");
        assert_eq!(
            requests,
            vec!["/index.html", "/print.css"],
            "screen must not fetch the print-only stylesheet"
        );
    }

    #[test]
    fn browser_session_computes_layout_using_external_stylesheets() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut requests = Vec::new();

            while requests.len() < 2 && Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let request = read_request(&mut stream);
                        let request_path = request
                            .split_ascii_whitespace()
                            .nth(1)
                            .unwrap_or("")
                            .to_owned();

                        match request_path.as_str() {
                            "/index.html" => respond(
                                &mut stream,
                                "text/html; charset=utf-8",
                                "<!doctype html><html><head><link rel=\"stylesheet\" href=\"/layout.css\"></head><body><main id=\"container\"><p id=\"paragraph\">Hello browser layout</p></main></body></html>",
                            ),
                            "/layout.css" => respond(
                                &mut stream,
                                "text/css; charset=utf-8",
                                "#container { width: 200px; margin: 5px; padding: 10px; border-width: 2px; } #paragraph { height: 30px; margin-bottom: 0; }",
                            ),
                            _ => respond(
                                &mut stream,
                                "text/plain; charset=utf-8",
                                "unexpected request",
                            ),
                        }

                        requests.push(request_path);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("Test HTTP server failed: {error}"),
                }
            }

            requests
        });

        let mut session = KatzBrowserSession::new().unwrap();
        session
            .navigate(&format!("http://{address}/index.html"))
            .unwrap();

        let (layout, report) = session
            .layout(katz_layout::LayoutOptions::new(400.0))
            .unwrap();

        assert_eq!(report.discovered, 1);
        assert_eq!(report.loaded, 1);
        assert_eq!(report.skipped, 0);
        assert!(report.errors.is_empty());

        let runtime = session.runtime().unwrap();
        let document = runtime.document();

        let container_id = find_id(&document, document.root(), "container").unwrap();
        let paragraph_id = find_id(&document, document.root(), "paragraph").unwrap();

        let container = layout.get(container_id).unwrap();
        assert_eq!(container.border_box.x, 5.0);
        assert_eq!(container.border_box.y, 5.0);
        assert_eq!(container.border_box.width, 224.0);
        assert_eq!(container.border_box.height, 54.0);
        assert_eq!(container.content_box.width, 200.0);

        let paragraph = layout.get(paragraph_id).unwrap();
        assert_eq!(paragraph.border_box.x, 17.0);
        assert_eq!(paragraph.border_box.y, 17.0);
        assert_eq!(paragraph.border_box.width, 200.0);
        assert_eq!(paragraph.border_box.height, 30.0);

        let requests = server.join().expect("HTTP test server panicked");
        assert_eq!(
            requests,
            vec!["/index.html", "/layout.css"],
            "expected one document request and one stylesheet request"
        );
    }

    #[test]
    fn browser_session_lays_out_line_breaks_and_inherited_white_space() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut requests = Vec::new();

            while requests.len() < 2 && Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let request = read_request(&mut stream);
                        let request_path = request
                            .split_ascii_whitespace()
                            .nth(1)
                            .unwrap_or("")
                            .to_owned();

                        match request_path.as_str() {
                            "/index.html" => respond(
                                &mut stream,
                                "text/html; charset=utf-8",
                                "<!doctype html><html><head><link rel=\"stylesheet\" href=\"/inline.css\"></head><body><main id=\"container\"><p id=\"line\">alpha<br id=\"line-break\"><span id=\"after-break\">beta</span></p><div id=\"preserved\"><span id=\"preserved-span\">alpha\n  beta</span></div></main></body></html>",
                            ),
                            "/inline.css" => respond(
                                &mut stream,
                                "text/css; charset=utf-8",
                                "#container { max-width: 240px; margin: 0 auto; } #line { margin-bottom: 0; } #preserved { white-space: pre; }",
                            ),
                            _ => respond(
                                &mut stream,
                                "text/plain; charset=utf-8",
                                "unexpected request",
                            ),
                        }

                        requests.push(request_path);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("Test HTTP server failed: {error}"),
                }
            }

            requests
        });

        let mut session = KatzBrowserSession::new().unwrap();
        session
            .navigate(&format!("http://{address}/index.html"))
            .unwrap();

        let (layout, report) = session
            .layout(katz_layout::LayoutOptions::new(400.0))
            .unwrap();

        assert_eq!(report.discovered, 1);
        assert_eq!(report.loaded, 1);
        assert_eq!(report.skipped, 0);
        assert!(report.errors.is_empty());

        let runtime = session.runtime().unwrap();
        let document = runtime.document();

        let container_id = find_id(&document, document.root(), "container").unwrap();
        let line_id = find_id(&document, document.root(), "line").unwrap();
        let break_id = find_id(&document, document.root(), "line-break").unwrap();
        let after_break_id = find_id(&document, document.root(), "after-break").unwrap();
        let preserved_id = find_id(&document, document.root(), "preserved").unwrap();
        let preserved_span_id = find_id(&document, document.root(), "preserved-span").unwrap();

        let first_text_id = document.get(line_id).unwrap().children()[0];
        let after_break_text_id = document.get(after_break_id).unwrap().children()[0];
        let preserved_text_id = document.get(preserved_span_id).unwrap().children()[0];

        // External CSS constrains and centers the container.
        let container = layout.get(container_id).unwrap();
        assert_eq!(container.border_box.x, 80.0);
        assert_eq!(container.border_box.width, 240.0);

        // A real <br> moves following inline content to the next line.
        let line = layout.get(line_id).unwrap();
        assert_eq!(line.content_box.height, 40.0);

        let break_fragment = layout
            .fragments()
            .iter()
            .find(|fragment| fragment.node_id == break_id)
            .unwrap();
        assert_eq!(break_fragment.rect.y, 0.0);

        let first_fragment = layout
            .fragments()
            .iter()
            .find(|fragment| fragment.node_id == first_text_id)
            .unwrap();
        let after_break_fragment = layout
            .fragments()
            .iter()
            .find(|fragment| fragment.node_id == after_break_text_id)
            .unwrap();

        assert_eq!(first_fragment.rect.y, 0.0);
        assert_eq!(after_break_fragment.rect.y, 20.0);

        // white-space: pre on the parent is inherited by the nested span.
        let preserved = layout.get(preserved_id).unwrap();
        assert_eq!(preserved.border_box.y, 40.0);
        assert_eq!(preserved.content_box.height, 40.0);

        let preserved_fragments = layout
            .fragments()
            .iter()
            .filter(|fragment| fragment.node_id == preserved_text_id)
            .collect::<Vec<_>>();

        assert_eq!(
            preserved_fragments
                .iter()
                .map(|fragment| fragment.text.as_str())
                .collect::<Vec<_>>(),
            vec!["alpha", "", "  beta"]
        );
        assert_eq!(preserved_fragments[0].rect.y, 40.0);
        assert_eq!(preserved_fragments[2].rect.y, 60.0);

        let requests = server.join().expect("HTTP test server panicked");
        assert_eq!(
            requests,
            vec!["/index.html", "/inline.css"],
            "expected one document request and one external stylesheet request"
        );
    }

    #[test]
    fn browser_session_lays_out_mixed_inline_and_block_descendants() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut requests = Vec::new();

            while requests.len() < 2 && Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let request = read_request(&mut stream);
                        let request_path = request
                            .split_ascii_whitespace()
                            .nth(1)
                            .unwrap_or("")
                            .to_owned();

                        match request_path.as_str() {
                            "/index.html" => respond(
                                &mut stream,
                                "text/html; charset=utf-8",
                                "<!doctype html><html><head><link rel=\"stylesheet\" href=\"/mixed.css\"></head><body><main id=\"host\"><span id=\"wrapper\">before<div id=\"block\">inside</div>after</span></main></body></html>",
                            ),
                            "/mixed.css" => respond(
                                &mut stream,
                                "text/css; charset=utf-8",
                                "#host { width: 240px; } #block { height: 30px; }",
                            ),
                            _ => respond(
                                &mut stream,
                                "text/plain; charset=utf-8",
                                "unexpected request",
                            ),
                        }

                        requests.push(request_path);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("Test HTTP server failed: {error}"),
                }
            }

            requests
        });

        let mut session = KatzBrowserSession::new().unwrap();
        session
            .navigate(&format!("http://{address}/index.html"))
            .unwrap();

        let (layout, report) = session
            .layout(katz_layout::LayoutOptions::new(400.0))
            .unwrap();

        assert_eq!(report.discovered, 1);
        assert_eq!(report.loaded, 1);
        assert_eq!(report.skipped, 0);
        assert!(report.errors.is_empty());

        let runtime = session.runtime().unwrap();
        let document = runtime.document();

        let host_id = find_id(&document, document.root(), "host").unwrap();
        let wrapper_id = find_id(&document, document.root(), "wrapper").unwrap();
        let block_id = find_id(&document, document.root(), "block").unwrap();

        let wrapper_children = document.get(wrapper_id).unwrap().children();
        assert_eq!(wrapper_children.len(), 3);

        let before_text_id = wrapper_children[0];
        let after_text_id = wrapper_children[2];

        let fragment_for = |node_id| {
            layout
                .fragments()
                .iter()
                .find(|fragment| fragment.node_id == node_id)
                .unwrap()
        };

        // The parent expands to include the first inline line, nested block,
        // and resumed inline line.
        let host = layout.get(host_id).unwrap();
        assert_eq!(host.content_box.width, 240.0);
        assert_eq!(host.content_box.height, 70.0);

        // The nested block occupies its own block-flow position.
        let block = layout.get(block_id).unwrap();
        assert_eq!(block.border_box.x, 0.0);
        assert_eq!(block.border_box.y, 20.0);
        assert_eq!(block.border_box.width, 240.0);
        assert_eq!(block.border_box.height, 30.0);

        // Inline content before and after the nested block remains in order.
        assert_eq!(fragment_for(before_text_id).rect.y, 0.0);
        assert_eq!(fragment_for(after_text_id).rect.y, 50.0);

        // The inline wrapper has two separate fragments and excludes the
        // nested block's own text and geometry.
        let wrapper = layout.get(wrapper_id).unwrap();
        assert_eq!(wrapper.fragments.len(), 2);
        assert_eq!(wrapper.fragments[0].y, 0.0);
        assert_eq!(wrapper.fragments[1].y, 50.0);

        let requests = server.join().expect("HTTP test server panicked");
        assert_eq!(
            requests,
            vec!["/index.html", "/mixed.css"],
            "expected one document request and one external stylesheet request"
        );
    }

    #[test]
    fn browser_session_applies_inline_box_decorations_and_vertical_alignment() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut requests = Vec::new();

            while requests.len() < 2 && Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let request = read_request(&mut stream);
                        let request_path = request
                            .split_ascii_whitespace()
                            .nth(1)
                            .unwrap_or("")
                            .to_owned();

                        match request_path.as_str() {
                            "/index.html" => respond(
                                &mut stream,
                                "text/html; charset=utf-8",
                                "<!doctype html><html><head><link rel=\"stylesheet\" href=\"/inline.css\"></head><body><p id=\"paragraph\"><span id=\"decorated\">hello</span>tail<span id=\"raised\">up</span></p><div id=\"after\">after</div><p id=\"leading\">line height</p></body></html>",
                            ),
                            "/inline.css" => respond(
                                &mut stream,
                                "text/css; charset=utf-8",
                                "#decorated { margin: 0 3px; padding: 2px 4px; border-width: 1px; } #raised { vertical-align: super; } #leading { line-height: 1.5; } #paragraph { margin-bottom: 0; }",
                            ),
                            _ => respond(
                                &mut stream,
                                "text/plain; charset=utf-8",
                                "unexpected request",
                            ),
                        }

                        requests.push(request_path);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("Test HTTP server failed: {error}"),
                }
            }

            requests
        });

        let mut session = KatzBrowserSession::new().unwrap();
        session
            .navigate(&format!("http://{address}/index.html"))
            .unwrap();

        let (layout, report) = session
            .layout(katz_layout::LayoutOptions::new(200.0))
            .unwrap();

        assert_eq!(report.discovered, 1);
        assert_eq!(report.loaded, 1);
        assert_eq!(report.skipped, 0);
        assert!(report.errors.is_empty());

        let runtime = session.runtime().unwrap();
        let document = runtime.document();

        let span_id = find_id(&document, document.root(), "decorated").unwrap();
        let paragraph_id = find_id(&document, document.root(), "paragraph").unwrap();
        let paragraph_children = document.get(paragraph_id).unwrap().children();

        assert_eq!(paragraph_children.len(), 3);
        let trailing_text_id = paragraph_children[1];

        let span = layout.get(span_id).unwrap();

        assert_eq!(span.content_box.x, 8.0);
        assert_eq!(span.content_box.width, 32.0);
        assert_eq!(span.padding_box.x, 4.0);
        assert_eq!(span.padding_box.width, 40.0);
        assert_eq!(span.border_box.x, 3.0);
        assert_eq!(span.border_box.width, 42.0);
        assert_eq!(span.border_box.height, 26.0);
        assert_eq!(span.margin_box.x, 0.0);
        assert_eq!(span.margin_box.width, 48.0);

        let trailing_fragment = layout
            .fragments()
            .iter()
            .find(|fragment| fragment.node_id == trailing_text_id)
            .unwrap();

        assert_eq!(trailing_fragment.rect.x, 48.0);
        assert_eq!(trailing_fragment.rect.y, 0.0);

        let raised_id = find_id(&document, document.root(), "raised").unwrap();
        let raised_text_id = document.get(raised_id).unwrap().children()[0];
        let raised_fragment = layout
            .fragments()
            .iter()
            .find(|fragment| fragment.node_id == raised_text_id)
            .unwrap();

        assert_eq!(raised_fragment.rect.y, -6.0);
        assert_eq!(layout.get(raised_id).unwrap().border_box.y, -6.0);

        assert_eq!(layout.get(paragraph_id).unwrap().content_box.height, 29.0);

        let after_id = find_id(&document, document.root(), "after").unwrap();
        assert_eq!(layout.get(after_id).unwrap().border_box.y, 29.0);

        let leading_id = find_id(&document, document.root(), "leading").unwrap();
        let leading_text_id = document.get(leading_id).unwrap().children()[0];
        let leading_fragment = layout
            .fragments()
            .iter()
            .find(|fragment| fragment.node_id == leading_text_id)
            .unwrap();

        assert_eq!(leading_fragment.rect.height, 24.0);
        assert_eq!(layout.get(leading_id).unwrap().content_box.height, 24.0);

        let requests = server.join().expect("HTTP test server panicked");
        assert_eq!(
            requests,
            vec!["/index.html", "/inline.css"],
            "expected one document request and one external stylesheet request"
        );
    }
}

#[cfg(test)]
mod link_destination_tests {
    use super::{Url, resolve_link_destination};
    use katz_core::KatzEngine;
    use katz_dom::{Document, NodeId};

    fn find_id(document: &Document, wanted: &str) -> NodeId {
        let mut pending = vec![document.root()];

        while let Some(id) = pending.pop() {
            let Some(node) = document.get(id) else {
                continue;
            };

            if document.get_attribute(id, "id").ok().flatten() == Some(wanted) {
                return id;
            }

            pending.extend(node.children().iter().copied());
        }

        panic!("element with id '{wanted}' not found");
    }

    #[test]
    fn resolves_nested_link_against_document_base_url() {
        let document = KatzEngine::new().parse_html(
            r#"
            <html>
              <head><base href="/docs/"></head>
              <body>
                <a id="link" href="next.html">
                  <span id="label">Open next page</span>
                </a>
              </body>
            </html>
            "#,
        );

        let target = find_id(&document, "label");
        let document_url = Url::parse("https://example.test/a/page.html").unwrap();

        let destination = resolve_link_destination(&document, target, &document_url).unwrap();

        assert_eq!(destination.as_str(), "https://example.test/docs/next.html");
    }

    #[test]
    fn refuses_unsupported_link_schemes_and_non_self_targets() {
        let document = KatzEngine::new().parse_html(
            r#"
            <html>
              <body>
                <a id="script" href="javascript:alert(1)">Unsafe</a>
                <a id="new-window" href="/other" target="_blank">New window</a>
                <a id="download" href="/file" download>Download</a>
              </body>
            </html>
            "#,
        );

        let document_url = Url::parse("https://example.test/index.html").unwrap();

        for id in ["script", "new-window", "download"] {
            let target = find_id(&document, id);
            assert!(
                resolve_link_destination(&document, target, &document_url).is_none(),
                "link '{id}' must not be activated"
            );
        }
    }
}

#[cfg(test)]
mod image_cache_key_tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn image_cache_key_separates_cors_and_credentials_policies() {
        let make_key = |mode, credentials_mode| {
            image_cache_key(
                "https://page.example".to_owned(),
                "https://cdn.example/image.png".to_owned(),
                ScriptResourceFetchOptions {
                    mode,
                    credentials_mode,
                },
            )
        };

        let no_cors = make_key(
            ScriptResourceRequestMode::NoCors,
            ScriptResourceCredentialsMode::SameOrigin,
        );
        let cors_anonymous = make_key(
            ScriptResourceRequestMode::Cors,
            ScriptResourceCredentialsMode::SameOrigin,
        );
        let cors_with_credentials = make_key(
            ScriptResourceRequestMode::Cors,
            ScriptResourceCredentialsMode::Include,
        );

        assert_ne!(no_cors, cors_anonymous);
        assert_ne!(cors_anonymous, cors_with_credentials);
        assert_eq!(
            cors_anonymous,
            make_key(
                ScriptResourceRequestMode::Cors,
                ScriptResourceCredentialsMode::SameOrigin,
            )
        );

        let keys: HashSet<_> = [no_cors, cors_anonymous, cors_with_credentials]
            .into_iter()
            .collect();
        assert_eq!(keys.len(), 3);
    }
}

#[cfg(test)]
mod browser_stylesheet_budget_tests {
    use super::{
        MAX_CACHED_COMPUTED_STYLESHEET_BYTES, MAX_CACHED_COMPUTED_STYLESHEETS,
        computed_stylesheet_cache_fits, media_context_for_layout,
    };
    use katz_css::{MediaContext, MediaType};
    use katz_layout::LayoutOptions;

    #[test]
    fn stylesheet_cache_obeys_entry_and_aggregate_byte_limits() {
        assert!(computed_stylesheet_cache_fits(0, 0, 1024));
        assert!(computed_stylesheet_cache_fits(
            MAX_CACHED_COMPUTED_STYLESHEETS - 1,
            MAX_CACHED_COMPUTED_STYLESHEET_BYTES - 1,
            1,
        ));
        assert!(!computed_stylesheet_cache_fits(
            MAX_CACHED_COMPUTED_STYLESHEETS,
            0,
            1,
        ));
        assert!(!computed_stylesheet_cache_fits(
            0,
            MAX_CACHED_COMPUTED_STYLESHEET_BYTES,
            1,
        ));
        assert!(!computed_stylesheet_cache_fits(0, usize::MAX, 1));
    }

    #[test]
    fn layout_viewport_width_fills_an_unspecified_media_context() {
        let context = media_context_for_layout(MediaContext::default(), LayoutOptions::new(800.9));

        assert_eq!(context.media_type, MediaType::Screen);
        assert_eq!(context.viewport_width_px, Some(800));
    }

    #[test]
    fn explicit_media_viewport_width_is_preserved() {
        let context = media_context_for_layout(
            MediaContext {
                media_type: MediaType::Print,
                viewport_width_px: Some(640),
            },
            LayoutOptions::new(1280.0),
        );

        assert_eq!(context.media_type, MediaType::Print);
        assert_eq!(context.viewport_width_px, Some(640));
    }
}
