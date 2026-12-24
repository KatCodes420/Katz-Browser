// Parent-process renderer smoke tests and fixture servers.

use std::{
    error::Error,
    io::{self, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    sync::{
        Arc,
        mpsc::{self, Receiver, RecvTimeoutError},
    },
    thread,
    time::{Duration, Instant},
};

use katz_broker::{DocumentContextId, NavigationDocument, ResourceManager};
use katz_browser::KatzBrowserSession;
use katz_core::JsValue;
use katz_gui::renderer_host::RendererProcessHost;
use katz_layout::LayoutOptions;
use katz_net::KatzNetworkLoader;
use url::Url;

type RendererSmokeServer<const N: usize> = (
    SocketAddr,
    Arc<std::sync::Mutex<[usize; N]>>,
    thread::JoinHandle<io::Result<()>>,
    mpsc::Sender<()>,
);

use super::renderer_runtime::{
    RENDERER_COMPATIBILITY_CSS, RENDERER_COMPATIBILITY_FONT, RENDERER_COMPATIBILITY_HTML,
    RENDERER_COMPATIBILITY_SCRIPT, RENDERER_COMPATIBILITY_SVG, RENDERER_NAVIGATION_SMOKE_HTML,
    RENDERER_NAVIGATION_SMOKE_SCRIPT,
};

use katz_ipc::{
    AssembledRendererFrame, BrowserInputModifiers, HtmlVideoPlaybackCommand, IPC_PROTOCOL_VERSION,
    IpcMessage, IpcMessageKind, read_message, read_renderer_frame_payload, write_document_response,
    write_message,
};

#[cfg(not(windows))]
use std::process::{Command, Stdio};

#[cfg(not(windows))]
fn renderer_process_command(
    executable: &std::path::Path,
    arguments: &[&str],
) -> io::Result<Command> {
    #[cfg(target_os = "linux")]
    {
        katz_sandbox::renderer_command(executable, arguments, None)
    }

    #[cfg(not(target_os = "linux"))]
    {
        let mut command = Command::new(executable);
        command.env_clear().args(arguments);
        Ok(command)
    }
}

fn receive_renderer_message(
    receiver: &Receiver<io::Result<IpcMessage>>,
    timeout: Duration,
) -> io::Result<IpcMessage> {
    match receiver.recv_timeout(timeout) {
        Ok(result) => result,
        Err(RecvTimeoutError::Timeout) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "renderer IPC timed out",
        )),
        Err(RecvTimeoutError::Disconnected) => Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "renderer IPC closed",
        )),
    }
}

enum RendererProcessEvent {
    Message(IpcMessage),
    Frame(AssembledRendererFrame),
}

fn read_renderer_process_event<R: Read>(
    reader: &mut R,
    expected_context_id: [u8; 16],
) -> io::Result<RendererProcessEvent> {
    let message = read_message(reader)?;

    if matches!(&message.kind, IpcMessageKind::RendererFrameStart { .. }) {
        let frame = read_renderer_frame_payload(reader, message, expected_context_id)?;
        return Ok(RendererProcessEvent::Frame(frame));
    }

    Ok(RendererProcessEvent::Message(message))
}

fn receive_renderer_process_event(
    receiver: &Receiver<io::Result<RendererProcessEvent>>,
    timeout: Duration,
) -> io::Result<RendererProcessEvent> {
    match receiver.recv_timeout(timeout) {
        Ok(result) => result,
        Err(RecvTimeoutError::Timeout) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "renderer process event timed out",
        )),
        Err(RecvTimeoutError::Disconnected) => Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "renderer process output closed",
        )),
    }
}

fn receive_renderer_process_message(
    receiver: &Receiver<io::Result<RendererProcessEvent>>,
    timeout: Duration,
) -> io::Result<IpcMessage> {
    match receive_renderer_process_event(receiver, timeout)? {
        RendererProcessEvent::Message(message) => Ok(message),
        RendererProcessEvent::Frame(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected renderer frame during control handshake",
        )),
    }
}

fn read_http_request_headers(stream: &mut TcpStream) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 512];

    while !bytes.windows(4).any(|window| window == b"\r\n\r\n") {
        let count = stream.read(&mut buffer)?;

        if count == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "client closed before completing HTTP headers",
            ));
        }

        bytes.extend_from_slice(&buffer[..count]);

        if bytes.len() > 16 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "HTTP request headers exceeded the test limit",
            ));
        }
    }

    Ok(bytes)
}

fn start_resource_smoke_server() -> io::Result<(SocketAddr, thread::JoinHandle<io::Result<()>>)> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let address = listener.local_addr()?;

    let server = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);

        let (mut stream, _) = loop {
            match listener.accept() {
                Ok(connection) => break connection,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "resource smoke-test server received no connection",
                        ));
                    }

                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => return Err(error),
            }
        };

        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        let request = read_http_request_headers(&mut stream)?;
        let request_line = request
            .split(|byte| *byte == b'\n')
            .next()
            .unwrap_or_default();

        if !request_line.starts_with(b"GET /resource.txt ") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected resource smoke-test HTTP request",
            ));
        }

        let body = b"Katz Browser IPC resource smoke test";
        let headers = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );

        stream.write_all(headers.as_bytes())?;
        stream.write_all(body)?;
        stream.flush()
    });

    Ok((address, server))
}

fn start_document_smoke_server() -> io::Result<(SocketAddr, thread::JoinHandle<io::Result<()>>)> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let address = listener.local_addr()?;

    let server = thread::spawn(move || {
        for _ in 0..2 {
            let deadline = Instant::now() + Duration::from_secs(15);

            let (mut stream, _) = loop {
                match listener.accept() {
                    Ok(connection) => break connection,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        if Instant::now() >= deadline {
                            return Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "document smoke-test server received no expected request",
                            ));
                        }
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => return Err(error),
                }
            };

            stream.set_read_timeout(Some(Duration::from_secs(5)))?;
            let request = read_http_request_headers(&mut stream)?;
            let request_line = request
                .split(|byte| *byte == b'\n')
                .next()
                .unwrap_or_default();

            let (content_type, body): (&str, &[u8]) =
                if request_line.starts_with(b"GET /index.html ") {
                    (
                        "text/html; charset=utf-8",
                        RENDERER_NAVIGATION_SMOKE_HTML.as_bytes(),
                    )
                } else if request_line.starts_with(b"GET /smoke.js ") {
                    (
                        "text/javascript; charset=utf-8",
                        RENDERER_NAVIGATION_SMOKE_SCRIPT.as_bytes(),
                    )
                } else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "unexpected document smoke-test HTTP request path",
                    ));
                };

            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );

            stream.write_all(headers.as_bytes())?;
            stream.write_all(body)?;
            stream.flush()?;
        }

        Ok(())
    });

    Ok((address, server))
}

fn run_renderer_document_smoke_exchange<W: Write>(
    input: &mut W,
    receiver: &Receiver<io::Result<RendererProcessEvent>>,
    manager: &mut ResourceManager,
    document: &NavigationDocument,
) -> Result<(), Box<dyn Error>> {
    let context_id = *document.context_id.as_bytes();

    write_message(
        input,
        &IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id: 0,
            kind: IpcMessageKind::DocumentContextAssigned {
                document_context_id: context_id,
                document_url: document.final_url.as_str().to_owned(),
            },
        },
    )?;

    write_document_response(
        input,
        context_id,
        &document.content_type,
        document.body.as_bytes(),
    )?;

    let deadline = Instant::now() + Duration::from_secs(20);
    let mut shutdown_sent = false;
    let mut rendered_frame: Option<AssembledRendererFrame> = None;

    loop {
        while let Some(batch) = manager.try_next_response_batch() {
            for message in &batch.messages {
                write_message(input, message)?;
            }

            manager.complete_response_delivery(batch.request_id)?;
        }

        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "renderer document execution did not finish before deadline",
            )
            .into());
        }

        let message = match receiver.recv_timeout(Duration::from_millis(10)) {
            Ok(Ok(RendererProcessEvent::Message(message))) => message,
            Ok(Ok(RendererProcessEvent::Frame(frame))) => {
                if rendered_frame.is_some() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "renderer sent more than one frame during the smoke test",
                    )
                    .into());
                }

                rendered_frame = Some(frame);
                continue;
            }
            Ok(Err(error)) => return Err(error.into()),
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "renderer document IPC closed unexpectedly",
                )
                .into());
            }
        };

        match &message.kind {
            IpcMessageKind::ResourceRequest { .. } if !shutdown_sent => {
                manager.handle_resource_request(&message)?;
            }
            IpcMessageKind::ResourceCancel { .. } if !shutdown_sent => {
                let acknowledgement = manager.handle_resource_cancel(&message)?;
                write_message(input, &acknowledgement)?;
            }
            IpcMessageKind::DocumentContextReadyToCommit {
                document_context_id,
            } if !shutdown_sent
                && message.request_id == 0
                && *document_context_id == context_id =>
            {
                let frame = rendered_frame.take().ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "renderer became ready without sending a page frame",
                    )
                })?;

                if frame.frame_id != 1 || frame.width != 1024 || frame.height != 768 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "renderer frame metadata did not match the smoke-test viewport",
                    )
                    .into());
                }

                if !frame.pixels.iter().any(|pixel| *pixel != 0x00ff_ffff) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "renderer frame contains no painted page content",
                    )
                    .into());
                }

                eprintln!(
                    "Validated renderer frame {} ({}x{}) with painted page content.",
                    frame.frame_id, frame.width, frame.height
                );
                let mut previous_pixels = frame.pixels.clone();
                let mut previous_frame_id = frame.frame_id;

                if manager.commit_navigation(document.context_id)?.is_some() {
                    return Err(io::Error::other(
                        "document smoke test unexpectedly replaced an existing context",
                    )
                    .into());
                }

                write_message(
                    input,
                    &IpcMessage {
                        protocol_version: IPC_PROTOCOL_VERSION,
                        request_id: 0,
                        kind: IpcMessageKind::DocumentContextCommitted {
                            document_context_id: context_id,
                        },
                    },
                )?;

                // Prove that input is dispatched inside the persistent child
                // and that resulting focus/scroll changes return as new frames.
                for (key, code, pressed, expect_pixels_to_change) in [
                    ("Tab", "Tab", true, true),
                    ("Tab", "Tab", false, false),
                    ("ArrowDown", "ArrowDown", true, true),
                    ("ArrowDown", "ArrowDown", false, false),
                ] {
                    write_message(
                        input,
                        &IpcMessage {
                            protocol_version: IPC_PROTOCOL_VERSION,
                            request_id: 0,
                            kind: IpcMessageKind::BrowserKeyboardEvent {
                                document_context_id: context_id,
                                key: key.to_owned(),
                                code: code.to_owned(),
                                pressed,
                                repeat: false,
                                modifiers: BrowserInputModifiers {
                                    shift_key: false,
                                    ctrl_key: false,
                                    alt_key: false,
                                    meta_key: false,
                                },
                                text: None,
                            },
                        },
                    )?;

                    let updated_frame =
                        match receive_renderer_process_event(receiver, Duration::from_secs(5))? {
                            RendererProcessEvent::Frame(frame) => frame,
                            RendererProcessEvent::Message(_) => {
                                return Err(io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    "renderer sent a control message instead of an input frame",
                                )
                                .into());
                            }
                        };

                    if updated_frame.frame_id <= previous_frame_id {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "renderer input frame ID did not advance",
                        )
                        .into());
                    }

                    if expect_pixels_to_change && updated_frame.pixels == previous_pixels {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("renderer input {key} did not change the rendered frame"),
                        )
                        .into());
                    }

                    previous_frame_id = updated_frame.frame_id;
                    previous_pixels = updated_frame.pixels;
                }

                write_message(
                    input,
                    &IpcMessage {
                        protocol_version: IPC_PROTOCOL_VERSION,
                        request_id: 2,
                        kind: IpcMessageKind::Shutdown,
                    },
                )?;

                shutdown_sent = true;
            }
            IpcMessageKind::ShutdownAck if shutdown_sent && message.request_id == 2 => {
                return Ok(());
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "renderer sent an unexpected document-process message",
                )
                .into());
            }
        }
    }
}

fn run_renderer_resource_smoke_exchange<W: Write>(
    input: &mut W,
    receiver: &Receiver<io::Result<IpcMessage>>,
    manager: &mut ResourceManager,
    context_id: DocumentContextId,
    document_url: &Url,
) -> Result<(), Box<dyn Error>> {
    write_message(
        input,
        &IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id: 0,
            kind: IpcMessageKind::DocumentContextAssigned {
                document_context_id: *context_id.as_bytes(),
                document_url: document_url.as_str().to_owned(),
            },
        },
    )?;

    let request = receive_renderer_message(receiver, Duration::from_secs(5))?;

    if !matches!(&request.kind, IpcMessageKind::ResourceRequest { .. }) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "renderer did not send the expected resource request",
        )
        .into());
    }

    manager.handle_resource_request(&request)?;

    let deadline = Instant::now() + Duration::from_secs(10);

    let batch = loop {
        if let Some(batch) = manager.try_next_response_batch() {
            break batch;
        }

        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "browser resource broker did not complete the request",
            )
            .into());
        }

        thread::sleep(Duration::from_millis(5));
    };

    if batch.request_id != request.request_id {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "broker response request ID did not match the renderer request",
        )
        .into());
    }

    for message in &batch.messages {
        if let IpcMessageKind::ResourceFailure {
            error,
            message: detail,
            limit,
        } = &message.kind
        {
            return Err(io::Error::other(format!(
                "resource broker failure for request {}: {error:?}: {detail} (limit={limit:?})",
                batch.request_id
            ))
            .into());
        }

        write_message(input, message)?;
    }

    manager.complete_response_delivery(batch.request_id)?;

    let ready = receive_renderer_message(receiver, Duration::from_secs(5))?;

    match ready.kind {
        IpcMessageKind::DocumentContextReadyToCommit {
            document_context_id,
        } if ready.request_id == 0 && document_context_id == *context_id.as_bytes() => {}
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "renderer sent an invalid document commit readiness message",
            )
            .into());
        }
    }

    if manager.commit_navigation(context_id)?.is_some() {
        return Err(io::Error::other(
            "resource smoke test unexpectedly replaced an existing document",
        )
        .into());
    }

    write_message(
        input,
        &IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id: 0,
            kind: IpcMessageKind::DocumentContextCommitted {
                document_context_id: *context_id.as_bytes(),
            },
        },
    )?;

    write_message(
        input,
        &IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id: 2,
            kind: IpcMessageKind::Shutdown,
        },
    )?;

    let acknowledgement = receive_renderer_message(receiver, Duration::from_secs(5))?;

    if acknowledgement.request_id != 2 || acknowledgement.kind != IpcMessageKind::ShutdownAck {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "renderer shutdown acknowledgement failed",
        )
        .into());
    }

    Ok(())
}

#[cfg(not(windows))]
fn wait_for_renderer_exit(child: &mut std::process::Child, timeout: Duration) -> io::Result<()> {
    let deadline = Instant::now() + timeout;

    loop {
        if let Some(status) = child.try_wait()? {
            return if status.success() {
                Ok(())
            } else {
                Err(io::Error::other("renderer exited unsuccessfully"))
            };
        }

        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "renderer process did not exit before deadline",
            ));
        }

        thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(not(windows))]
pub(super) fn renderer_document_smoke_test() -> Result<(), Box<dyn Error>> {
    let (address, server) = start_document_smoke_server()?;
    let requested_url = Url::parse(&format!("http://{address}/index.html"))?;

    let network = KatzNetworkLoader::new().map_err(|error| {
        io::Error::other(format!("network loader initialization failed: {error:?}"))
    })?;
    let mut manager = ResourceManager::new(network);

    let document = manager.fetch_navigation_document(&requested_url)?;
    let context_id = document.context_id;

    let executable = std::env::current_exe()?;
    let mut command = renderer_process_command(&executable, &["--renderer-document-process"])?;
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let mut child = command.spawn()?;

    let expected_pid = child.id();
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "renderer stdout unavailable"))?;

    let (sender, receiver) = mpsc::sync_channel(3);
    let reader = thread::spawn(move || {
        let mut output = stdout;

        loop {
            let result = read_renderer_process_event(&mut output, *context_id.as_bytes());
            let finished = result.is_err();

            if sender.send(result).is_err() || finished {
                break;
            }
        }
    });

    let result: Result<(), Box<dyn Error>> = (|| {
        let mut input = child.stdin.take().ok_or_else(|| {
            io::Error::new(io::ErrorKind::BrokenPipe, "renderer stdin unavailable")
        })?;

        let hello = receive_renderer_process_message(&receiver, Duration::from_secs(5))?;

        match hello.kind {
            IpcMessageKind::RendererHello { process_id }
                if hello.request_id == 1 && process_id == expected_pid => {}
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "renderer document-test identity handshake failed",
                )
                .into());
            }
        }

        write_message(
            &mut input,
            &IpcMessage {
                protocol_version: IPC_PROTOCOL_VERSION,
                request_id: 1,
                kind: IpcMessageKind::BrowserReady,
            },
        )?;

        run_renderer_document_smoke_exchange(&mut input, &receiver, &mut manager, &document)?;

        drop(input);
        wait_for_renderer_exit(&mut child, Duration::from_secs(5))?;
        Ok(())
    })();

    if result.is_err() {
        manager.abort_navigation(context_id);
        let _ = child.kill();
        let _ = child.wait();
    }

    let reader_panicked = reader.join().is_err();
    let server_result = server.join();

    result?;

    if reader_panicked {
        return Err(io::Error::other("renderer IPC reader thread panicked").into());
    }

    server_result.map_err(|_| io::Error::other("document smoke-test server thread panicked"))??;

    println!("Renderer document navigation IPC smoke test succeeded.");
    Ok(())
}

#[cfg(not(windows))]
pub(super) fn renderer_resource_smoke_test() -> Result<(), Box<dyn Error>> {
    let (address, server) = start_resource_smoke_server()?;
    let document_url = Url::parse(&format!("http://{address}/index.html"))?;
    let network = KatzNetworkLoader::new().map_err(|error| {
        io::Error::other(format!("network loader initialization failed: {error:?}"))
    })?;
    let mut manager = ResourceManager::new(network);
    let context_id = manager.begin_navigation(&document_url)?;

    let executable = std::env::current_exe()?;
    let mut command = renderer_process_command(&executable, &["--renderer-process"])?;
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let mut child = command.spawn()?;

    let expected_pid = child.id();
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "renderer stdout unavailable"))?;

    let (sender, receiver) = mpsc::sync_channel(4);
    let reader = thread::spawn(move || {
        let mut output = stdout;

        for _ in 0..4 {
            let result = read_message(&mut output);
            let finished = result.is_err();

            if sender.send(result).is_err() || finished {
                break;
            }
        }
    });

    let result: Result<(), Box<dyn Error>> = (|| {
        let mut input = child.stdin.take().ok_or_else(|| {
            io::Error::new(io::ErrorKind::BrokenPipe, "renderer stdin unavailable")
        })?;

        let hello = receive_renderer_message(&receiver, Duration::from_secs(5))?;

        match hello.kind {
            IpcMessageKind::RendererHello { process_id }
                if hello.request_id == 1 && process_id == expected_pid => {}
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "renderer resource-test identity handshake failed",
                )
                .into());
            }
        }

        write_message(
            &mut input,
            &IpcMessage {
                protocol_version: IPC_PROTOCOL_VERSION,
                request_id: 1,
                kind: IpcMessageKind::BrowserReady,
            },
        )?;

        run_renderer_resource_smoke_exchange(
            &mut input,
            &receiver,
            &mut manager,
            context_id,
            &document_url,
        )?;

        drop(input);
        wait_for_renderer_exit(&mut child, Duration::from_secs(5))?;
        Ok(())
    })();

    if result.is_err() {
        manager.abort_navigation(context_id);
        let _ = child.kill();
        let _ = child.wait();
    }

    let reader_panicked = reader.join().is_err();
    let server_result = server.join();

    result?;

    if reader_panicked {
        return Err(io::Error::other("renderer IPC reader thread panicked").into());
    }

    server_result.map_err(|_| io::Error::other("resource smoke-test server thread panicked"))??;

    println!("Renderer resource broker IPC smoke test succeeded.");
    Ok(())
}

#[cfg(windows)]
pub(super) fn renderer_document_smoke_test() -> Result<(), Box<dyn Error>> {
    let (address, server) = start_document_smoke_server()?;
    let requested_url = Url::parse(&format!("http://{address}/index.html"))?;

    let network = KatzNetworkLoader::new().map_err(|error| {
        io::Error::other(format!("network loader initialization failed: {error:?}"))
    })?;
    let mut manager = ResourceManager::new(network);

    let document = manager.fetch_navigation_document(&requested_url)?;
    let context_id = document.context_id;

    let executable = std::env::current_exe()?;
    let mut renderer = katz_sandbox::spawn_renderer_with_mode(
        &executable,
        katz_sandbox::RendererLaunchMode::DocumentTransfer,
    )?;
    let expected_pid = renderer.process_id();

    let stdout = renderer
        .take_stdout()
        .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "renderer stdout unavailable"))?;

    let mut input = renderer
        .take_stdin()
        .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "renderer stdin unavailable"))?;

    let (sender, receiver) = mpsc::sync_channel(3);
    let reader = thread::spawn(move || {
        let mut output = stdout;

        loop {
            let result = read_renderer_process_event(&mut output, *context_id.as_bytes());
            let finished = result.is_err();

            if sender.send(result).is_err() || finished {
                break;
            }
        }
    });

    let mut result: Result<(), Box<dyn Error>> = (|| {
        let hello = receive_renderer_process_message(&receiver, Duration::from_secs(5))?;

        match hello.kind {
            IpcMessageKind::RendererHello { process_id }
                if hello.request_id == 1 && process_id == expected_pid => {}
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "AppContainer document renderer identity handshake failed",
                )
                .into());
            }
        }

        write_message(
            &mut input,
            &IpcMessage {
                protocol_version: IPC_PROTOCOL_VERSION,
                request_id: 1,
                kind: IpcMessageKind::BrowserReady,
            },
        )?;

        run_renderer_document_smoke_exchange(&mut input, &receiver, &mut manager, &document)?;

        Ok(())
    })();

    drop(input);

    if result.is_ok() {
        if let Err(error) = renderer.shutdown(Duration::from_secs(5)) {
            result = Err(io::Error::other(format!(
                "AppContainer renderer shutdown failed: {error:?}"
            ))
            .into());
        }
    } else {
        manager.abort_navigation(context_id);
        // Dropping the renderer closes the Job Object and kills the child.
        drop(renderer);
    }

    let reader_panicked = reader.join().is_err();
    let server_result = server.join();

    result?;

    if reader_panicked {
        return Err(io::Error::other("renderer IPC reader thread panicked").into());
    }

    server_result.map_err(|_| io::Error::other("document smoke-test server thread panicked"))??;

    println!("AppContainer document navigation IPC smoke test succeeded.");
    Ok(())
}

#[cfg(windows)]
pub(super) fn renderer_resource_smoke_test() -> Result<(), Box<dyn Error>> {
    let (address, server) = start_resource_smoke_server()?;
    let document_url = Url::parse(&format!("http://{address}/index.html"))?;
    let network = KatzNetworkLoader::new().map_err(|error| {
        io::Error::other(format!("network loader initialization failed: {error:?}"))
    })?;
    let mut manager = ResourceManager::new(network);
    let context_id = manager.begin_navigation(&document_url)?;

    let executable = std::env::current_exe()?;
    let mut renderer = katz_sandbox::spawn_renderer(&executable)?;
    let expected_pid = renderer.process_id();

    let stdout = renderer
        .take_stdout()
        .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "renderer stdout unavailable"))?;

    let mut input = renderer
        .take_stdin()
        .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "renderer stdin unavailable"))?;

    let (sender, receiver) = mpsc::sync_channel(4);
    let reader = thread::spawn(move || {
        let mut output = stdout;

        for _ in 0..4 {
            let result = read_message(&mut output);
            let finished = result.is_err();

            if sender.send(result).is_err() || finished {
                break;
            }
        }
    });

    let mut result: Result<(), Box<dyn Error>> = (|| {
        let hello = receive_renderer_message(&receiver, Duration::from_secs(5))?;

        match hello.kind {
            IpcMessageKind::RendererHello { process_id }
                if hello.request_id == 1 && process_id == expected_pid => {}
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "sandbox renderer resource-test identity handshake failed",
                )
                .into());
            }
        }

        write_message(
            &mut input,
            &IpcMessage {
                protocol_version: IPC_PROTOCOL_VERSION,
                request_id: 1,
                kind: IpcMessageKind::BrowserReady,
            },
        )?;

        run_renderer_resource_smoke_exchange(
            &mut input,
            &receiver,
            &mut manager,
            context_id,
            &document_url,
        )?;

        Ok(())
    })();

    drop(input);

    if result.is_ok() {
        if let Err(error) = renderer.shutdown(Duration::from_secs(5)) {
            result = Err(
                io::Error::other(format!("sandbox renderer shutdown failed: {error:?}")).into(),
            );
        }
    } else {
        manager.abort_navigation(context_id);
        // Dropping the renderer closes the Job Object and kills the child.
        drop(renderer);
    }

    let reader_panicked = reader.join().is_err();
    let server_result = server.join();

    if result.is_err() {
        match &server_result {
            Ok(Err(error)) => eprintln!("resource smoke-test server failed: {error:?}"),
            Err(_) => eprintln!("resource smoke-test server thread panicked"),
            Ok(Ok(())) => {}
        }
    }

    result?;

    if reader_panicked {
        return Err(io::Error::other("renderer IPC reader thread panicked").into());
    }

    server_result.map_err(|_| io::Error::other("resource smoke-test server thread panicked"))??;

    println!("AppContainer renderer resource broker IPC smoke test succeeded.");
    Ok(())
}

#[cfg(not(windows))]
pub(super) fn renderer_bootstrap_smoke_test() -> Result<(), Box<dyn Error>> {
    let executable = std::env::current_exe()?;
    let mut command = renderer_process_command(&executable, &["--renderer-process"])?;
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let mut child = command.spawn()?;

    let expected_pid = child.id();
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "renderer stdout unavailable"))?;

    let (sender, receiver) = mpsc::sync_channel(2);
    let reader = thread::spawn(move || {
        let mut output = stdout;
        for _ in 0..2 {
            let result = read_message(&mut output);
            let finished = result.is_err();
            if sender.send(result).is_err() || finished {
                break;
            }
        }
    });

    let result: Result<(), Box<dyn Error>> = (|| {
        let mut input = child.stdin.take().ok_or_else(|| {
            io::Error::new(io::ErrorKind::BrokenPipe, "renderer stdin unavailable")
        })?;

        let hello = receive_renderer_message(&receiver, Duration::from_secs(5))?;
        match hello.kind {
            IpcMessageKind::RendererHello { process_id }
                if hello.request_id == 1 && process_id == expected_pid => {}
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "renderer identity handshake failed",
                )
                .into());
            }
        }

        write_message(
            &mut input,
            &IpcMessage {
                protocol_version: IPC_PROTOCOL_VERSION,
                request_id: 1,
                kind: IpcMessageKind::BrowserReady,
            },
        )?;

        write_message(
            &mut input,
            &IpcMessage {
                protocol_version: IPC_PROTOCOL_VERSION,
                request_id: 2,
                kind: IpcMessageKind::Shutdown,
            },
        )?;

        let acknowledgement = receive_renderer_message(&receiver, Duration::from_secs(5))?;
        if acknowledgement.request_id != 2 || acknowledgement.kind != IpcMessageKind::ShutdownAck {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "renderer shutdown acknowledgement failed",
            )
            .into());
        }

        drop(input);
        wait_for_renderer_exit(&mut child, Duration::from_secs(5))?;
        Ok(())
    })();

    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }

    if reader.join().is_err() && result.is_ok() {
        return Err(io::Error::other("renderer IPC reader thread panicked").into());
    }

    result
}

#[cfg(windows)]
pub(super) fn renderer_bootstrap_smoke_test() -> Result<(), Box<dyn Error>> {
    let executable = std::env::current_exe()?;
    let mut renderer = katz_sandbox::spawn_renderer(&executable)?;
    let expected_pid = renderer.process_id();

    let stdout = renderer
        .take_stdout()
        .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "renderer stdout unavailable"))?;

    let mut input = renderer
        .take_stdin()
        .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "renderer stdin unavailable"))?;

    let (sender, receiver) = mpsc::sync_channel(2);

    let reader = thread::spawn(move || {
        let mut output = stdout;

        for _ in 0..2 {
            let result = read_message(&mut output);
            let finished = result.is_err();

            if sender.send(result).is_err() || finished {
                break;
            }
        }
    });

    let mut result: Result<(), Box<dyn Error>> = (|| {
        let hello = receive_renderer_message(&receiver, Duration::from_secs(5))?;

        match hello.kind {
            IpcMessageKind::RendererHello { process_id }
                if hello.request_id == 1 && process_id == expected_pid => {}
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "sandbox renderer identity handshake failed",
                )
                .into());
            }
        }

        write_message(
            &mut input,
            &IpcMessage {
                protocol_version: IPC_PROTOCOL_VERSION,
                request_id: 1,
                kind: IpcMessageKind::BrowserReady,
            },
        )?;

        write_message(
            &mut input,
            &IpcMessage {
                protocol_version: IPC_PROTOCOL_VERSION,
                request_id: 2,
                kind: IpcMessageKind::Shutdown,
            },
        )?;

        let acknowledgement = receive_renderer_message(&receiver, Duration::from_secs(5))?;

        if acknowledgement.request_id != 2 || acknowledgement.kind != IpcMessageKind::ShutdownAck {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "sandbox renderer shutdown acknowledgement failed",
            )
            .into());
        }

        Ok(())
    })();

    drop(input);

    if result.is_ok() {
        if let Err(error) = renderer.shutdown(Duration::from_secs(5)) {
            result = Err(
                io::Error::other(format!("sandbox renderer shutdown failed: {error:?}")).into(),
            );
        }
    } else {
        // Dropping the renderer closes the Job Object and kills the child.
        drop(renderer);
    }

    if reader.join().is_err() && result.is_ok() {
        return Err(io::Error::other("renderer IPC reader thread panicked").into());
    }

    result
}

fn send_renderer_smoke_key_event(
    host: &mut RendererProcessHost,
    context_id: [u8; 16],
    key: &str,
    pressed: bool,
) -> io::Result<()> {
    host.send_input_message(IpcMessageKind::BrowserKeyboardEvent {
        document_context_id: context_id,
        key: key.to_owned(),
        code: key.to_owned(),
        pressed,
        repeat: false,
        modifiers: BrowserInputModifiers {
            shift_key: false,
            ctrl_key: false,
            alt_key: false,
            meta_key: false,
        },
        text: None,
    })
}

fn wait_for_renderer_frame_after(
    host: &mut RendererProcessHost,
    previous_frame_id: u64,
    timeout: Duration,
) -> io::Result<()> {
    let deadline = Instant::now() + timeout;

    loop {
        host.poll()?;
        if host
            .latest_frame()
            .is_some_and(|frame| frame.frame_id > previous_frame_id)
        {
            return Ok(());
        }

        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "renderer did not produce the expected follow-up frame",
            ));
        }

        thread::sleep(Duration::from_millis(5));
    }
}

fn drain_renderer_frames_until_idle(
    host: &mut RendererProcessHost,
    idle_for: Duration,
    timeout: Duration,
) -> io::Result<u64> {
    let start_frame_id = host.latest_frame().map_or(0, |frame| frame.frame_id);
    let mut latest_frame_id = start_frame_id;
    let mut last_progress = Instant::now();
    let deadline = Instant::now() + timeout;

    loop {
        host.poll()?;
        let current_frame_id = host.latest_frame().map_or(0, |frame| frame.frame_id);
        if current_frame_id > latest_frame_id {
            latest_frame_id = current_frame_id;
            last_progress = Instant::now();
        }

        if last_progress.elapsed() >= idle_for {
            return Ok(latest_frame_id.saturating_sub(start_frame_id));
        }

        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "renderer did not drain its input burst",
            ));
        }

        thread::sleep(Duration::from_millis(2));
    }
}

pub(super) fn renderer_host_smoke_test() -> Result<(), Box<dyn Error>> {
    let (address, server) = start_document_smoke_server()?;
    let requested_url = Url::parse(&format!("http://{address}/index.html"))?;

    let mut host = RendererProcessHost::launch(&requested_url)?;

    let initial_frame = host.latest_frame().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "renderer host returned no initial frame",
        )
    })?;

    if initial_frame.width != 1024 || initial_frame.height != 768 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "renderer host returned unexpected initial frame dimensions",
        )
        .into());
    }

    let context_id = host.document_context_id();
    let mut previous_frame_id = initial_frame.frame_id;
    let mut previous_pixels = initial_frame.pixels.clone();

    for (key, pressed, expect_pixels_to_change) in [
        ("Tab", true, true),
        ("Tab", false, false),
        ("ArrowDown", true, true),
        ("ArrowDown", false, false),
    ] {
        host.send_input_message(IpcMessageKind::BrowserKeyboardEvent {
            document_context_id: context_id,
            key: key.to_owned(),
            code: key.to_owned(),
            pressed,
            repeat: false,
            modifiers: BrowserInputModifiers {
                shift_key: false,
                ctrl_key: false,
                alt_key: false,
                meta_key: false,
            },
            text: None,
        })?;

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            host.poll()?;

            let current_frame = host.latest_frame().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "renderer host lost its latest frame",
                )
            })?;

            if current_frame.frame_id > previous_frame_id {
                if expect_pixels_to_change && current_frame.pixels == previous_pixels {
                    return Err(io::Error::other(format!(
                        "renderer input {key} did not change the returned frame"
                    ))
                    .into());
                }

                previous_frame_id = current_frame.frame_id;
                previous_pixels.clone_from(&current_frame.pixels);
                break;
            }

            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("renderer did not return a frame after {key}"),
                )
                .into());
            }

            thread::sleep(Duration::from_millis(5));
        }
    }

    // Use a small viewport for the burst so the test stresses input queue
    // back-pressure without retaining large full-page frame buffers.
    let before_resize = host.latest_frame().map_or(0, |frame| frame.frame_id);
    host.send_viewport_resize(160, 120)?;
    wait_for_renderer_frame_after(&mut host, before_resize, Duration::from_secs(5))?;

    let resized_frame = host.latest_frame().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "renderer lost its resized frame",
        )
    })?;
    if resized_frame.width != 160 || resized_frame.height != 120 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "renderer did not apply the burst-test viewport size",
        )
        .into());
    }

    let burst_baseline = resized_frame.pixels.clone();
    let burst_start_frame_id = resized_frame.frame_id;

    // Alternate real press/release transitions for one physical key. Sending
    // more than the 256-entry inbox capacity while the host is not polling
    // fills the renderer queue behind the bounded frame-event channel. The
    // same-key eviction policy must keep the IPC reader alive.
    const INPUT_BURST_TRANSITIONS: usize = 280;
    for index in 0..INPUT_BURST_TRANSITIONS {
        send_renderer_smoke_key_event(&mut host, context_id, "ArrowDown", index % 2 == 0)?;
    }

    let frames_after_burst = drain_renderer_frames_until_idle(
        &mut host,
        Duration::from_millis(250),
        Duration::from_secs(20),
    )?;
    if frames_after_burst < 32 {
        return Err(io::Error::other(format!(
            "renderer processed too few frames after the input burst: {frames_after_burst}"
        ))
        .into());
    }

    let burst_frame = host.latest_frame().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "renderer lost its burst frame")
    })?;
    if burst_frame.pixels == burst_baseline {
        return Err(io::Error::other(
            "ArrowDown input burst did not change the scrolled page frame",
        )
        .into());
    }

    // Follow the keyboard burst with interleaved pointer and wheel input.
    // Alternation prevents adjacent-event coalescing from hiding either path.
    const MIXED_INPUT_PAIRS: usize = 24;
    for index in 0..MIXED_INPUT_PAIRS {
        let client_x = 20.0 + ((index * 37) % 120) as f64;
        let client_y = 10.0 + ((index * 19) % 100) as f64;

        host.send_input_message(IpcMessageKind::BrowserPointerMove {
            document_context_id: context_id,
            client_x,
            client_y,
            buttons: 0,
            modifiers: BrowserInputModifiers {
                shift_key: false,
                ctrl_key: false,
                alt_key: false,
                meta_key: false,
            },
        })?;

        host.send_input_message(IpcMessageKind::BrowserWheel {
            document_context_id: context_id,
            client_x,
            client_y,
            delta_x: 0.0,
            delta_y: 24.0,
        })?;
    }

    let frames_after_mixed = drain_renderer_frames_until_idle(
        &mut host,
        Duration::from_millis(250),
        Duration::from_secs(20),
    )?;
    let expected_mixed_frames = (MIXED_INPUT_PAIRS * 2) as u64;
    if frames_after_mixed < expected_mixed_frames {
        return Err(io::Error::other(format!(
            "renderer processed too few frames after mixed pointer/wheel input: expected at least {expected_mixed_frames}, got {frames_after_mixed}"
        ))
        .into());
    }

    // Exercise primary mouse-button press/release transitions over IPC.
    const MOUSE_BUTTON_PAIRS: usize = 16;
    for _ in 0..MOUSE_BUTTON_PAIRS {
        host.send_input_message(IpcMessageKind::BrowserMouseButton {
            document_context_id: context_id,
            client_x: 80.0,
            client_y: 60.0,
            button: 0,
            buttons: 1,
            pressed: true,
            modifiers: BrowserInputModifiers {
                shift_key: false,
                ctrl_key: false,
                alt_key: false,
                meta_key: false,
            },
        })?;

        host.send_input_message(IpcMessageKind::BrowserMouseButton {
            document_context_id: context_id,
            client_x: 80.0,
            client_y: 60.0,
            button: 0,
            buttons: 0,
            pressed: false,
            modifiers: BrowserInputModifiers {
                shift_key: false,
                ctrl_key: false,
                alt_key: false,
                meta_key: false,
            },
        })?;
    }

    let frames_after_mouse = drain_renderer_frames_until_idle(
        &mut host,
        Duration::from_millis(250),
        Duration::from_secs(20),
    )?;
    let expected_mouse_frames = (MOUSE_BUTTON_PAIRS * 2) as u64;
    if frames_after_mouse < expected_mouse_frames {
        return Err(io::Error::other(format!(
            "renderer processed too few mouse-button frames: expected at least {expected_mouse_frames}, got {frames_after_mouse}"
        ))
        .into());
    }

    // A fresh input after the burst proves the renderer is still consuming
    // controls rather than merely returning already-buffered frames.
    let before_follow_up = host
        .latest_frame()
        .map_or(burst_start_frame_id, |frame| frame.frame_id);
    send_renderer_smoke_key_event(&mut host, context_id, "ArrowUp", true)?;
    wait_for_renderer_frame_after(&mut host, before_follow_up, Duration::from_secs(5))?;

    let before_release = host
        .latest_frame()
        .map_or(before_follow_up, |frame| frame.frame_id);
    send_renderer_smoke_key_event(&mut host, context_id, "ArrowUp", false)?;
    wait_for_renderer_frame_after(&mut host, before_release, Duration::from_secs(5))?;

    host.shutdown(Duration::from_secs(5))?;

    server
        .join()
        .map_err(|_| io::Error::other("renderer host smoke-test server panicked"))??;

    println!(
        "Persistent renderer host smoke test passed: {INPUT_BURST_TRANSITIONS} keyboard transitions, {MIXED_INPUT_PAIRS} pointer/wheel pairs, {MOUSE_BUTTON_PAIRS} mouse-button pairs, {frames_after_burst} keyboard-burst frames, {frames_after_mixed} mixed-input frames, {frames_after_mouse} mouse-button frames."
    );
    Ok(())
}

fn start_renderer_compatibility_server() -> io::Result<RendererSmokeServer<5>> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let address = listener.local_addr()?;

    let request_counts = std::sync::Arc::new(std::sync::Mutex::new([0usize; 5]));
    let server_counts = std::sync::Arc::clone(&request_counts);
    let (stop_sender, stop_receiver) = mpsc::channel();

    let server = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(60);

        loop {
            match stop_receiver.try_recv() {
                Ok(()) | Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
                Err(mpsc::TryRecvError::Empty) => {}
            }

            let (mut stream, _) = match listener.accept() {
                Ok(connection) => connection,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "compatibility fixture server timed out",
                        ));
                    }
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(error) => return Err(error),
            };

            stream.set_read_timeout(Some(Duration::from_secs(5)))?;
            let request = read_http_request_headers(&mut stream)?;
            let request_line = request
                .split(|byte| *byte == b'\n')
                .next()
                .unwrap_or_default();

            let request_path = request_line
                .split(|byte| *byte == b' ')
                .nth(1)
                .and_then(|bytes| std::str::from_utf8(bytes).ok())
                .unwrap_or("");

            let (index, content_type, body): (usize, &str, &[u8]) = match request_path {
                "/index.html" => (
                    0,
                    "text/html; charset=utf-8",
                    RENDERER_COMPATIBILITY_HTML.as_bytes(),
                ),
                "/theme.css" => (
                    1,
                    "text/css; charset=utf-8",
                    RENDERER_COMPATIBILITY_CSS.as_bytes(),
                ),
                "/app.js" => (
                    2,
                    "text/javascript; charset=utf-8",
                    RENDERER_COMPATIBILITY_SCRIPT.as_bytes(),
                ),
                "/marker.svg" => (3, "image/svg+xml", RENDERER_COMPATIBILITY_SVG.as_bytes()),
                "/font.woff2" => (4, "font/woff2", RENDERER_COMPATIBILITY_FONT),
                other => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("unexpected compatibility fixture request: {other}"),
                    ));
                }
            };

            {
                let mut counts = server_counts
                    .lock()
                    .map_err(|_| io::Error::other("fixture request counter poisoned"))?;
                counts[index] += 1;
            }

            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );

            stream.write_all(headers.as_bytes())?;
            stream.write_all(body)?;
            stream.flush()?;
        }
    });

    Ok((address, request_counts, server, stop_sender))
}

const RENDERER_HTML_VIDEO_SMOKE_HTML: &str = r#"<!doctype html>
<html>
<head><meta charset="utf-8"></head>
<body style="margin:0;padding:0">
  <video id="ipc-video" src="/video.webm" width="640" height="360"
         controls style="display:block"></video>
  <div style="height:1200px"></div>
</body>
</html>"#;

const RENDERER_HTML_VIDEO_SMOKE_WEBM: &[u8] =
    include_bytes!("../../katz-media/tests/fixtures/tiny-vp9-opus.webm");

fn start_renderer_html_video_smoke_server() -> io::Result<RendererSmokeServer<2>> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let address = listener.local_addr()?;

    let request_counts = Arc::new(std::sync::Mutex::new([0usize; 2]));
    let server_counts = Arc::clone(&request_counts);
    let (stop_sender, stop_receiver) = mpsc::channel();

    let server = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(90);

        loop {
            match stop_receiver.try_recv() {
                Ok(()) | Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
                Err(mpsc::TryRecvError::Empty) => {}
            }

            let (mut stream, _) = match listener.accept() {
                Ok(connection) => connection,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "HTML video smoke-test server timed out",
                        ));
                    }
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(error) => return Err(error),
            };

            stream.set_read_timeout(Some(Duration::from_secs(5)))?;
            let request = read_http_request_headers(&mut stream)?;
            let request_line = request
                .split(|byte| *byte == b'\n')
                .next()
                .unwrap_or_default();

            let request_path = request_line
                .split(|byte| *byte == b' ')
                .nth(1)
                .and_then(|bytes| std::str::from_utf8(bytes).ok())
                .unwrap_or("");

            let (index, content_type, body): (usize, &str, &[u8]) = match request_path {
                "/index.html" => (
                    0,
                    "text/html; charset=utf-8",
                    RENDERER_HTML_VIDEO_SMOKE_HTML.as_bytes(),
                ),
                "/video.webm" => (1, "video/webm", RENDERER_HTML_VIDEO_SMOKE_WEBM),
                other => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("unexpected HTML video smoke-test request: {other}"),
                    ));
                }
            };

            {
                let mut counts = server_counts
                    .lock()
                    .map_err(|_| io::Error::other("video fixture request counter poisoned"))?;
                counts[index] += 1;
            }

            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );

            stream.write_all(headers.as_bytes())?;
            stream.write_all(body)?;
            stream.flush()?;
        }
    });

    Ok((address, request_counts, server, stop_sender))
}

fn wait_for_renderer_html_video_pcm_frame(
    host: &mut RendererProcessHost,
    timeout: Duration,
) -> io::Result<katz_ipc::AssembledRendererAudioFrame> {
    let deadline = Instant::now() + timeout;

    loop {
        host.poll()?;

        for event in host.take_html_video_audio_events() {
            if let katz_gui::renderer_host::RendererHtmlVideoAudioEvent::PcmFrame(frame) = event {
                return Ok(frame);
            }
        }

        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "isolated renderer did not send decoded HTML video PCM",
            ));
        }

        thread::sleep(Duration::from_millis(5));
    }
}

fn wait_for_renderer_html_video_command(
    host: &mut RendererProcessHost,
    expected_node_index: usize,
    expected_command: HtmlVideoPlaybackCommand,
    timeout: Duration,
) -> io::Result<f64> {
    let deadline = Instant::now() + timeout;

    loop {
        host.poll()?;

        let mut events = host.take_html_video_playback_events();
        if !events.is_empty() {
            if events.len() != 1 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "expected one video playback event, received {}",
                        events.len()
                    ),
                ));
            }

            let event = events.remove(0);
            if event.node_index != expected_node_index
                || event.command != expected_command
                || !event.media_time_seconds.is_finite()
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "unexpected HTML video playback event: node={}, command={:?}, time={}",
                        event.node_index, event.command, event.media_time_seconds
                    ),
                ));
            }

            return Ok(event.media_time_seconds);
        }

        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("renderer did not send playback command {expected_command:?}"),
            ));
        }

        thread::sleep(Duration::from_millis(5));
    }
}

fn wait_for_renderer_html_video_frame_change(
    host: &mut RendererProcessHost,
    previous_frame_id: u64,
    timeout: Duration,
) -> io::Result<bool> {
    let deadline = Instant::now() + timeout;

    loop {
        host.poll()?;

        // This smoke test validates video presentation without a physical
        // audio device. Drain PCM/status events to prevent bounded IPC
        // queues from backpressuring the renderer while video is advancing.
        let _ = host.take_html_video_audio_events();

        if host
            .latest_frame()
            .is_some_and(|frame| frame.frame_id > previous_frame_id)
        {
            return Ok(true);
        }

        if Instant::now() >= deadline {
            return Ok(false);
        }

        thread::sleep(Duration::from_millis(5));
    }
}

fn send_renderer_html_video_click(
    host: &mut RendererProcessHost,
    context_id: [u8; 16],
    x: f64,
    y: f64,
) -> io::Result<()> {
    for (pressed, buttons) in [(true, 1_u16), (false, 0_u16)] {
        host.send_input_message(IpcMessageKind::BrowserMouseButton {
            document_context_id: context_id,
            client_x: x,
            client_y: y,
            button: 0,
            buttons,
            pressed,
            modifiers: BrowserInputModifiers::default(),
        })?;
    }

    Ok(())
}

fn send_renderer_html_video_touch_drag(
    host: &mut RendererProcessHost,
    context_id: [u8; 16],
    down_x: f64,
    drag_start_x: f64,
    end_x: f64,
    y: f64,
    cancelled: bool,
) -> io::Result<()> {
    host.send_input_message(IpcMessageKind::BrowserMouseButton {
        document_context_id: context_id,
        client_x: down_x,
        client_y: y,
        button: 0,
        buttons: 1,
        pressed: true,
        modifiers: BrowserInputModifiers::default(),
    })?;

    host.send_input_message(IpcMessageKind::BrowserTouchDragStart {
        document_context_id: context_id,
        client_x: drag_start_x,
        client_y: y,
        modifiers: BrowserInputModifiers::default(),
    })?;

    // The host sends a pointer move immediately after the drag-start marker,
    // then sends pointer and wheel updates as the finger continues moving.
    host.send_input_message(IpcMessageKind::BrowserPointerMove {
        document_context_id: context_id,
        client_x: drag_start_x,
        client_y: y,
        buttons: 0,
        modifiers: BrowserInputModifiers::default(),
    })?;

    host.send_input_message(IpcMessageKind::BrowserWheel {
        document_context_id: context_id,
        client_x: drag_start_x,
        client_y: y,
        delta_x: 0.0,
        delta_y: 120.0,
    })?;

    host.send_input_message(IpcMessageKind::BrowserPointerMove {
        document_context_id: context_id,
        client_x: end_x,
        client_y: y,
        buttons: 0,
        modifiers: BrowserInputModifiers::default(),
    })?;

    host.send_input_message(IpcMessageKind::BrowserWheel {
        document_context_id: context_id,
        client_x: end_x,
        client_y: y,
        delta_x: 0.0,
        delta_y: 120.0,
    })?;

    if cancelled {
        host.send_input_message(IpcMessageKind::BrowserMouseCancel {
            document_context_id: context_id,
            client_x: end_x,
            client_y: y,
            buttons: 0,
            modifiers: BrowserInputModifiers::default(),
        })?;
    } else {
        host.send_input_message(IpcMessageKind::BrowserTouchDragEnd {
            document_context_id: context_id,
            client_x: end_x,
            client_y: y,
        })?;
    }

    Ok(())
}

fn pump_renderer_html_video_host(
    host: &mut RendererProcessHost,
    duration: Duration,
) -> io::Result<()> {
    let deadline = Instant::now() + duration;

    while Instant::now() < deadline {
        let _ = host.poll()?;
        thread::sleep(Duration::from_millis(5));
    }

    let _ = host.poll()?;
    Ok(())
}

pub(super) fn renderer_html_video_smoke_test() -> Result<(), Box<dyn Error>> {
    let (address, request_counts, server, stop_server) = start_renderer_html_video_smoke_server()?;
    let requested_url = Url::parse(&format!("http://{address}/index.html"))?;

    let test_result = (|| -> Result<(usize, usize, usize), Box<dyn Error>> {
        let mut host = RendererProcessHost::launch(&requested_url)?;

        let initial_frame_id = host.latest_frame().map_or(0, |frame| frame.frame_id);
        host.send_viewport_resize(1024, 768)?;
        wait_for_renderer_frame_after(&mut host, initial_frame_id, Duration::from_secs(5))?;

        let frame = host.latest_frame().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "HTML video renderer returned no initial frame",
            )
        })?;

        if frame.width != 1024 || frame.height != 768 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "unexpected HTML video test viewport: {}x{}",
                    frame.width, frame.height
                ),
            )
            .into());
        }

        // Remote WebM/Opus parsing must stay in the isolated renderer.
        // The trusted parent receives bounded decoded PCM, never compressed
        // media bytes.
        let pcm_frame = wait_for_renderer_html_video_pcm_frame(&mut host, Duration::from_secs(10))?;

        let node_index = pcm_frame.node_index as usize;
        let channels = usize::from(pcm_frame.channels);

        if !(8_000..=192_000).contains(&pcm_frame.sample_rate)
            || channels == 0
            || channels > 8
            || pcm_frame.samples.is_empty()
            || pcm_frame.samples.len() % channels != 0
            || pcm_frame.samples.iter().any(|sample| !sample.is_finite())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "isolated renderer returned invalid PCM frame metadata or samples",
            )
            .into());
        }

        if !pcm_frame.samples.iter().any(|sample| sample.abs() > 0.0001) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "isolated renderer PCM frame contains no audible signal",
            )
            .into());
        }

        eprintln!(
            "Renderer smoke received {} PCM samples at {} Hz, {} channel(s), for DOM node {}",
            pcm_frame.samples.len(),
            pcm_frame.sample_rate,
            pcm_frame.channels,
            node_index
        );

        // Drive the child's real VP9 presentation loop with a deterministic
        // trusted audio clock. No physical audio device is opened by this test.
        let context_id = host.document_context_id();
        let mut observed_frame_id = host.latest_frame().map_or(0, |frame| frame.frame_id);
        let mut presented_frame_updates = 0usize;

        for media_time in [0.15_f64, 0.45, 0.75, 1.05, 1.35] {
            host.send_html_video_audio_clock(node_index, media_time, true, true)?;

            if wait_for_renderer_html_video_frame_change(
                &mut host,
                observed_frame_id,
                Duration::from_millis(600),
            )? {
                presented_frame_updates += 1;
                observed_frame_id = host
                    .latest_frame()
                    .map_or(observed_frame_id, |frame| frame.frame_id);
            }
        }

        if presented_frame_updates < 3 {
            return Err(io::Error::other(format!(
                "audio clock drove too few decoded video frame updates: {presented_frame_updates}"
            ))
            .into());
        }

        // The video element is fixed at (0,0), 640x360, with body margin zero.
        // These are the centers of the renderer's actual Play button and
        // timeline controls for that geometry.
        const PLAY_BUTTON: (f64, f64) = (35.0, 328.0);
        const TIMELINE_Y: f64 = 348.0;
        const TIMELINE_LEFT: f64 = 70.0;
        const TIMELINE_WIDTH: f64 = 558.0;
        const FIXTURE_DURATION_SECONDS: f64 = 1.508;

        let paused_position = {
            send_renderer_html_video_click(&mut host, context_id, PLAY_BUTTON.0, PLAY_BUTTON.1)?;

            wait_for_renderer_html_video_command(
                &mut host,
                node_index,
                HtmlVideoPlaybackCommand::Pause,
                Duration::from_secs(5),
            )?
        };

        if !(0.0..=FIXTURE_DURATION_SECONDS + 0.05).contains(&paused_position) {
            return Err(io::Error::other(format!(
                "Pause command reported an invalid media position: {paused_position}"
            ))
            .into());
        }

        send_renderer_html_video_click(&mut host, context_id, PLAY_BUTTON.0, PLAY_BUTTON.1)?;
        let _play_position = wait_for_renderer_html_video_command(
            &mut host,
            node_index,
            HtmlVideoPlaybackCommand::Play,
            Duration::from_secs(5),
        )?;

        // Return to the paused state before verifying a seek that must not
        // resume playback.
        send_renderer_html_video_click(&mut host, context_id, PLAY_BUTTON.0, PLAY_BUTTON.1)?;
        let _pause_position = wait_for_renderer_html_video_command(
            &mut host,
            node_index,
            HtmlVideoPlaybackCommand::Pause,
            Duration::from_secs(5),
        )?;

        let paused_seek_x = 489.0;
        let expected_paused_seek =
            FIXTURE_DURATION_SECONDS * ((paused_seek_x - TIMELINE_LEFT) / TIMELINE_WIDTH);

        send_renderer_html_video_click(&mut host, context_id, paused_seek_x, TIMELINE_Y)?;

        let paused_seek_position = wait_for_renderer_html_video_command(
            &mut host,
            node_index,
            HtmlVideoPlaybackCommand::Seek {
                resume_after_seek: false,
            },
            Duration::from_secs(5),
        )?;

        if (paused_seek_position - expected_paused_seek).abs() > 0.04 {
            return Err(io::Error::other(format!(
                "paused seek target mismatch: expected {expected_paused_seek:.3}s, got {paused_seek_position:.3}s"
            ))
            .into());
        }

        // Exercise the isolated touch-drag protocol while paused. Wheel
        // messages during the timeline capture must not scroll the document.
        let paused_touch_drag_x = 535.0;
        let expected_paused_touch_drag =
            FIXTURE_DURATION_SECONDS * ((paused_touch_drag_x - TIMELINE_LEFT) / TIMELINE_WIDTH);

        send_renderer_html_video_touch_drag(
            &mut host,
            context_id,
            170.0,
            320.0,
            paused_touch_drag_x,
            TIMELINE_Y,
            false,
        )?;

        let paused_touch_drag_position = wait_for_renderer_html_video_command(
            &mut host,
            node_index,
            HtmlVideoPlaybackCommand::Seek {
                resume_after_seek: false,
            },
            Duration::from_secs(5),
        )?;

        if (paused_touch_drag_position - expected_paused_touch_drag).abs() > 0.04 {
            return Err(io::Error::other(format!(
                "paused touch-drag seek mismatch: expected {expected_paused_touch_drag:.3}s, got {paused_touch_drag_position:.3}s"
            ))
            .into());
        }

        host.send_html_video_audio_clock(node_index, paused_touch_drag_position, true, false)?;
        pump_renderer_html_video_host(&mut host, Duration::from_millis(150))?;

        // Start the synthetic audio clock again. A cancelled timeline drag
        // must discard its preview and restore the original playing state.
        host.send_html_video_audio_clock(node_index, paused_touch_drag_position, true, true)?;
        pump_renderer_html_video_host(&mut host, Duration::from_millis(50))?;

        send_renderer_html_video_touch_drag(
            &mut host, context_id, 170.0, 300.0, 520.0, TIMELINE_Y, true,
        )?;

        let cancellation_resume_position = wait_for_renderer_html_video_command(
            &mut host,
            node_index,
            HtmlVideoPlaybackCommand::Play,
            Duration::from_secs(5),
        )?;

        if !cancellation_resume_position.is_finite() {
            return Err(io::Error::other(
                "cancelled touch drag restored playback with an invalid position",
            )
            .into());
        }

        pump_renderer_html_video_host(&mut host, Duration::from_millis(100))?;
        let unexpected_events = host.take_html_video_playback_events();
        if !unexpected_events.is_empty() {
            return Err(io::Error::other(format!(
                "cancelled touch drag unexpectedly emitted {} playback event(s)",
                unexpected_events.len()
            ))
            .into());
        }

        // A completed touch drag while playing must commit a seek and retain
        // the playing state.
        let playing_touch_drag_x = 405.0;
        let expected_playing_touch_drag =
            FIXTURE_DURATION_SECONDS * ((playing_touch_drag_x - TIMELINE_LEFT) / TIMELINE_WIDTH);

        send_renderer_html_video_touch_drag(
            &mut host,
            context_id,
            170.0,
            290.0,
            playing_touch_drag_x,
            TIMELINE_Y,
            false,
        )?;

        let playing_touch_drag_position = wait_for_renderer_html_video_command(
            &mut host,
            node_index,
            HtmlVideoPlaybackCommand::Seek {
                resume_after_seek: true,
            },
            Duration::from_secs(5),
        )?;

        if (playing_touch_drag_position - expected_playing_touch_drag).abs() > 0.04 {
            return Err(io::Error::other(format!(
                "playing touch-drag seek mismatch: expected {expected_playing_touch_drag:.3}s, got {playing_touch_drag_position:.3}s"
            ))
            .into());
        }

        host.send_html_video_audio_clock(node_index, playing_touch_drag_position, true, true)?;
        pump_renderer_html_video_host(&mut host, Duration::from_millis(50))?;

        let playing_seek_x = 210.0;
        let expected_playing_seek =
            FIXTURE_DURATION_SECONDS * ((playing_seek_x - TIMELINE_LEFT) / TIMELINE_WIDTH);

        send_renderer_html_video_click(&mut host, context_id, playing_seek_x, TIMELINE_Y)?;

        let playing_seek_position = wait_for_renderer_html_video_command(
            &mut host,
            node_index,
            HtmlVideoPlaybackCommand::Seek {
                resume_after_seek: true,
            },
            Duration::from_secs(5),
        )?;

        if (playing_seek_position - expected_playing_seek).abs() > 0.04 {
            return Err(io::Error::other(format!(
                "playing seek target mismatch: expected {expected_playing_seek:.3}s, got {playing_seek_position:.3}s"
            ))
            .into());
        }

        host.send_html_video_audio_clock(node_index, playing_seek_position, true, true)?;
        pump_renderer_html_video_host(&mut host, Duration::from_millis(250))?;

        host.shutdown(Duration::from_secs(5))?;

        Ok((
            pcm_frame.samples.len() * std::mem::size_of::<f32>(),
            presented_frame_updates,
            node_index,
        ))
    })();

    let _ = stop_server.send(());
    let server_result = server
        .join()
        .map_err(|_| io::Error::other("HTML video smoke-test server panicked"))?;

    let (pcm_bytes, presented_frames, node_index) = test_result?;
    server_result?;

    let counts = *request_counts
        .lock()
        .map_err(|_| io::Error::other("video fixture request counter poisoned"))?;

    if counts[0] < 1 || counts[1] < 1 {
        return Err(io::Error::other(format!(
            "broker did not request both HTML and WebM fixture resources: {counts:?}"
        ))
        .into());
    }

    println!(
        "Isolated HTML video IPC smoke test passed: {pcm_bytes} decoded PCM bytes in the received frame for DOM node {node_index}; {presented_frames} audio-clock-driven video frame updates; Pause, Play, mouse Seek, paused touch-drag Seek, playing touch-drag Seek and cancelled touch-drag playback restoration verified; broker requests [HTML, WebM]={counts:?}. Synthetic audio clock used; no audio device required."
    );

    Ok(())
}

pub(super) fn renderer_compatibility_smoke_test() -> Result<(), Box<dyn Error>> {
    let (address, request_counts, server, stop_server) = start_renderer_compatibility_server()?;
    let requested_url = Url::parse(&format!("http://{address}/index.html"))?;

    let test_result = (|| -> Result<(), Box<dyn Error>> {
        // First run the fixture in the normal in-process browser session.
        let mut session = KatzBrowserSession::new()?;
        let navigation = session.navigate(requested_url.as_str())?;

        if navigation.scripts.discovered != 1
            || navigation.scripts.executed != 1
            || !navigation.scripts.errors.is_empty()
        {
            return Err(io::Error::other(format!(
                "in-process external script execution failed: {:?}",
                navigation.scripts
            ))
            .into());
        }

        let (styles, stylesheet_report) = session.computed_styles()?;
        if stylesheet_report.discovered != 1
            || stylesheet_report.loaded != 1
            || !stylesheet_report.errors.is_empty()
        {
            return Err(io::Error::other(format!(
                "in-process stylesheet loading failed: {stylesheet_report:?}"
            ))
            .into());
        }
        drop(styles);

        let status = session.evaluate(r#"document.getElementById("status").textContent"#)?;
        let css_color = session.evaluate(
            r#"getComputedStyle(document.getElementById("css-marker")).backgroundColor"#,
        )?;
        let script_color = session.evaluate(
            r#"getComputedStyle(document.getElementById("script-marker")).backgroundColor"#,
        )?;

        if status != JsValue::String("script-ran".to_owned())
            || css_color != JsValue::String("blue".to_owned())
            || script_color != JsValue::String("red".to_owned())
        {
            return Err(io::Error::other(format!(
                "in-process DOM/style assertions failed: status={status:?}, CSS={css_color:?}, script={script_color:?}"
            ))
            .into());
        }

        // A visible @font-face is discovered during layout and fetched
        // asynchronously. Decode it on the session-owning thread.
        let layout_options = LayoutOptions::new(1024.0).with_viewport_height(768.0);
        let (_initial_layout, initial_layout_report) = session.layout(layout_options)?;

        if initial_layout_report.fonts.discovered != 1
            || initial_layout_report.fonts.skipped != 0
            || !initial_layout_report.fonts.errors.is_empty()
        {
            return Err(io::Error::other(format!(
                "in-process font discovery failed: {:?}",
                initial_layout_report.fonts
            ))
            .into());
        }

        let font_deadline = Instant::now() + Duration::from_secs(8);
        let font_completion = loop {
            let completion = session.process_async_font_completions();
            if completion.completed > 0 {
                break completion;
            }

            if Instant::now() >= font_deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "in-process WOFF2 font did not finish loading",
                )
                .into());
            }

            thread::sleep(Duration::from_millis(5));
        };

        if font_completion.loaded != 1
            || font_completion.failed != 0
            || !font_completion.errors.is_empty()
            || !font_completion.reflowed
            || !font_completion.reflow_errors.is_empty()
        {
            return Err(io::Error::other(format!(
                "in-process WOFF2 completion/reflow failed: {font_completion:?}"
            ))
            .into());
        }

        let font_reflow = session.take_reflowed_layout().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "loaded WOFF2 font did not produce a replacement layout",
            )
        })?;

        if font_reflow.report.fonts.loaded != 1 || !font_reflow.report.fonts.errors.is_empty() {
            return Err(io::Error::other(format!(
                "in-process reflow did not use the loaded font: {:?}",
                font_reflow.report.fonts
            ))
            .into());
        }

        // The initial layout also discovers the image. Wait for its
        // owner-thread decode after the font has completed.
        let image_deadline = Instant::now() + Duration::from_secs(8);
        let image_report = loop {
            let report = session.process_async_image_completions();
            if report.completed > 0 {
                break report;
            }

            if Instant::now() >= image_deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "in-process SVG image did not finish loading",
                )
                .into());
            }

            thread::sleep(Duration::from_millis(5));
        };

        if image_report.loaded != 1 || image_report.failed != 0 || !image_report.errors.is_empty() {
            return Err(io::Error::other(format!(
                "in-process image loading failed: {image_report:?}"
            ))
            .into());
        }

        let images = session.images_for_render();
        let image_bitmap = images.values().next().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "in-process image bitmap was not exposed for rendering",
            )
        })?;

        if image_bitmap.pixel_at(16, 16) != Some([0, 255, 0, 255]) {
            return Err(io::Error::other(format!(
                "in-process SVG bitmap has unexpected center pixel: {:?}",
                image_bitmap.pixel_at(16, 16)
            ))
            .into());
        }

        let normal_counts = *request_counts
            .lock()
            .map_err(|_| io::Error::other("fixture request counter poisoned"))?;

        if normal_counts.iter().any(|count| *count < 1) {
            return Err(io::Error::other(format!(
                "in-process mode did not request every fixture resource [HTML, CSS, JS, SVG, WOFF2]: {normal_counts:?}"
            ))
            .into());
        }

        drop(session);

        // Run the same URL through the persistent isolated renderer host.
        let mut host = RendererProcessHost::launch(&requested_url)?;
        let frame = host.latest_frame().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "isolated renderer returned no initial compatibility frame",
            )
        })?;

        // Keep the initial frame as the fallback-font baseline. Later
        // comparisons exclude SVG pixels so image completion cannot satisfy
        // the font-rendering assertion by itself.
        let initial_frame_snapshot = frame.clone();

        // Renderer pixels use packed 0x00RRGGBB values.
        let blue_pixels = frame
            .pixels
            .iter()
            .filter(|pixel| **pixel & 0x00ff_ffff == 0x0000_00ff)
            .count();
        let red_pixels = frame
            .pixels
            .iter()
            .filter(|pixel| **pixel & 0x00ff_ffff == 0x00ff_0000)
            .count();

        if blue_pixels < 100 || red_pixels < 100 {
            return Err(io::Error::other(format!(
                "isolated renderer did not paint both stylesheet and script colors: blue={blue_pixels}, red={red_pixels}"
            ))
            .into());
        }

        // Image and font loading are asynchronous. Wait for the SVG to
        // appear and for the renderer to submit a later frame after its
        // external font request has been brokered.
        let initial_frame_id = initial_frame_snapshot.frame_id;
        let baseline_width = usize::try_from(initial_frame_snapshot.width)
            .map_err(|_| io::Error::other("invalid initial framebuffer width"))?;

        if baseline_width == 0 {
            return Err(io::Error::other("initial framebuffer width is zero").into());
        }

        // Find the yellow font-marker rectangle in the fallback-font frame.
        let font_marker_bounds: Option<(u32, u32, u32, u32)> = initial_frame_snapshot
            .pixels
            .iter()
            .enumerate()
            .filter_map(|(index, pixel)| {
                if *pixel & 0x00ff_ffff != 0x00ff_ff00 {
                    return None;
                }

                Some((
                    u32::try_from(index % baseline_width).ok()?,
                    u32::try_from(index / baseline_width).ok()?,
                ))
            })
            .fold(None, |bounds, (x, y)| {
                Some(match bounds {
                    Some((min_x, min_y, max_x, max_y)) => {
                        (min_x.min(x), min_y.min(y), max_x.max(x), max_y.max(y))
                    }
                    None => (x, y, x, y),
                })
            });

        let Some((marker_min_x, marker_min_y, marker_max_x, marker_max_y)) = font_marker_bounds
        else {
            return Err(io::Error::other(
                "initial frame did not contain the yellow font-marker region",
            )
            .into());
        };

        let image_deadline = Instant::now() + Duration::from_secs(8);
        let (green_pixels, font_changed_pixels) = loop {
            host.poll()?;

            let current_frame = host.latest_frame().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "isolated renderer lost its compatibility frame",
                )
            })?;

            if current_frame.width != initial_frame_snapshot.width
                || current_frame.height != initial_frame_snapshot.height
                || current_frame.pixels.len() != initial_frame_snapshot.pixels.len()
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "isolated renderer changed framebuffer dimensions during font loading",
                )
                .into());
            }

            let count = current_frame
                .pixels
                .iter()
                .filter(|pixel| **pixel & 0x00ff_ffff == 0x0000_ff00)
                .count();

            // Count changes only inside the fixed font-marker region.
            // Exclude the unchanged yellow background.
            let font_marker_changed_pixels = initial_frame_snapshot
                .pixels
                .iter()
                .zip(current_frame.pixels.iter())
                .enumerate()
                .filter(|(index, (before, after))| {
                    let x = *index % baseline_width;
                    let y = *index / baseline_width;

                    let inside_font_marker = x >= marker_min_x as usize
                        && x <= marker_max_x as usize
                        && y >= marker_min_y as usize
                        && y <= marker_max_y as usize;

                    let before_rgb = **before & 0x00ff_ffff;
                    let after_rgb = **after & 0x00ff_ffff;

                    inside_font_marker
                        && before_rgb != after_rgb
                        && before_rgb != 0x00ff_ff00
                        && after_rgb != 0x00ff_ff00
                })
                .count();

            let current_counts = *request_counts
                .lock()
                .map_err(|_| io::Error::other("fixture request counter poisoned"))?;
            let font_requested = current_counts[4] > normal_counts[4];
            let renderer_submitted_update = current_frame.frame_id > initial_frame_id;

            if count >= 100
                && font_requested
                && renderer_submitted_update
                && font_marker_changed_pixels >= 16
            {
                break (count, font_marker_changed_pixels);
            }

            if Instant::now() >= image_deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "isolated SVG/font update timed out; green pixels={count}, font requested={font_requested}, font-marker pixel changes={font_marker_changed_pixels}, initial frame={initial_frame_id}, current frame={}",
                        current_frame.frame_id
                    ),
                )
                .into());
            }

            thread::sleep(Duration::from_millis(5));
        };

        let total_counts = *request_counts
            .lock()
            .map_err(|_| io::Error::other("fixture request counter poisoned"))?;

        let isolated_counts = [
            total_counts[0].saturating_sub(normal_counts[0]),
            total_counts[1].saturating_sub(normal_counts[1]),
            total_counts[2].saturating_sub(normal_counts[2]),
            total_counts[3].saturating_sub(normal_counts[3]),
            total_counts[4].saturating_sub(normal_counts[4]),
        ];

        if isolated_counts.iter().any(|count| *count < 1) {
            return Err(io::Error::other(format!(
                "isolated mode did not request every fixture resource: {isolated_counts:?}"
            ))
            .into());
        }

        host.shutdown(Duration::from_secs(5))?;

        println!(
            "Renderer compatibility passed: in-process DOM/CSS/SVG/WOFF2 assertions; isolated framebuffer contains {blue_pixels} blue, {red_pixels} red and {green_pixels} green pixels, with {font_changed_pixels} font-marker pixels changed after WOFF2 loading; requests [HTML, CSS, JS, SVG, WOFF2] normal={normal_counts:?}, isolated={isolated_counts:?}."
        );

        Ok(())
    })();

    let _ = stop_server.send(());
    let server_result = server
        .join()
        .map_err(|_| io::Error::other("compatibility fixture server panicked"))?;

    test_result?;
    server_result?;

    Ok(())
}
