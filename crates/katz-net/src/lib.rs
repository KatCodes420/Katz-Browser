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
//! client certificates, proxy configuration, HTTP caching, or a bounded
//! asynchronous executor.

use std::{collections::HashSet, fmt, io::Read, sync::Arc, time::Duration};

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
const MAX_REDIRECTS: usize = 20;

/// Blocking HTTP loader with a private in-memory cookie jar.
///
/// Construct one instance per browser storage context. Cookies received by
/// this instance are not shared with other loader instances.
#[derive(Clone)]
pub struct KatzNetworkLoader {
    client: Client,
    cookies: Arc<Jar>,
    timeout: Duration,
}

impl fmt::Debug for KatzNetworkLoader {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("KatzNetworkLoader")
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl KatzNetworkLoader {
    /// Create a loader with a 20-second total request timeout.
    pub fn new() -> Result<Self, ScriptResourceError> {
        Self::with_timeout(DEFAULT_TIMEOUT)
    }

    /// Create a loader with a caller-selected total request timeout.
    pub fn with_timeout(timeout: Duration) -> Result<Self, ScriptResourceError> {
        if timeout.is_zero() {
            return Err(ScriptResourceError::Blocked(
                "The network request timeout must be greater than zero".to_owned(),
            ));
        }

        // Automatic redirects and ambient proxy discovery are disabled.
        // A host-configured proxy can be added when proxy policy is explicit.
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

        Ok(Self {
            client,
            cookies: Arc::new(Jar::default()),
            timeout,
        })
    }

    fn fetch(
        &self,
        request: &ScriptResourceRequest,
        options: &ScriptResourceFetchOptions,
    ) -> Result<ScriptResourceFetchResponse, ScriptResourceError> {
        validate_serialized_origin(&request.origin)?;

        let mut current = resolve_request_url(request)?;
        let mut visited = HashSet::new();
        visited.insert(current.clone());

        let mut redirects = 0usize;
        let mut response_tainted = false;
        let mut redirect_tainted = false;

        loop {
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

            return self.finish_response(response, &current, request.max_bytes, cors_tainted);
        }
    }

    fn finish_response(
        &self,
        response: Response,
        final_url: &Url,
        max_bytes: usize,
        cors_validated: bool,
    ) -> Result<ScriptResourceFetchResponse, ScriptResourceError> {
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
        // buffering an unbounded response.
        let read_limit = max_bytes_u64.saturating_add(1);
        let mut body_bytes = Vec::new();
        let mut limited_response = response.take(read_limit);

        limited_response
            .read_to_end(&mut body_bytes)
            .map_err(|error| {
                ScriptResourceError::Failed(format!(
                    "Could not read the HTTP response body: {error}"
                ))
            })?;

        if body_bytes.len() > max_bytes {
            return Err(ScriptResourceError::TooLarge { limit: max_bytes });
        }

        let body = String::from_utf8(body_bytes).map_err(|_| {
            ScriptResourceError::Blocked("The script response body is not valid UTF-8".to_owned())
        })?;

        Ok(ScriptResourceFetchResponse {
            response: ScriptResourceResponse {
                body,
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

    // This first version completes immediately on the calling thread. It
    // honors the options-aware API but is not yet a nonblocking executor.
    fn start_load_with_options(
        &self,
        request: &ScriptResourceRequest,
        options: &ScriptResourceFetchOptions,
        completion: katz_core::ScriptResourceFetchCompletion,
    ) -> Result<(), ScriptResourceError> {
        completion(self.fetch(request, options));
        Ok(())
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
        // Both loopback addresses reach this one listener, but they are
        // different origins because their IP addresses differ.
        let listener = TcpListener::bind("0.0.0.0:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let url_a = Url::parse(&format!("http://127.0.0.1:{port}/script.js")).unwrap();
        let url_b = Url::parse(&format!("http://127.0.0.2:{port}/script.js")).unwrap();
        let url_a_final = Url::parse(&format!("http://127.0.0.1:{port}/final.js")).unwrap();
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

        listener.set_nonblocking(true).unwrap();

        let captured = Arc::new(Mutex::new(Vec::new()));
        let captured_thread = Arc::clone(&captured);

        let server = thread::spawn(move || {
            for response_text in responses {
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
}
