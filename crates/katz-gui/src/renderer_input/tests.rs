use super::*;

use katz_core::JsValue;

use crate::host_scroll::{TouchEndOutcome, TouchInputState, TouchStartOutcome};
use crate::{focused_element, page_text_control_value};

fn start_local_click_server(
    pages: Vec<(&'static str, &'static str)>,
    request_count: usize,
) -> (String, std::thread::JoinHandle<()>) {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;
    use std::time::Duration;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();

    let server = thread::spawn(move || {
        for _ in 0..request_count {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();

            let mut request = [0_u8; 8192];
            let length = stream.read(&mut request).unwrap();
            let request_text = String::from_utf8_lossy(&request[..length]);

            let request_path = request_text
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or("/");

            let page = pages
                .iter()
                .find(|(path, _)| *path == request_path)
                .map(|(_, body)| *body);

            let (status, body) = page
                .map(|body| ("200 OK", body))
                .unwrap_or(("404 Not Found", "<h1>Not found</h1>"));

            let response = format!(
                "HTTP/1.1 {status}\r\n\
                 Content-Type: text/html; charset=utf-8\r\n\
                 Content-Length: {}\r\n\
                 Connection: close\r\n\
                 \r\n\
                 {body}",
                body.len()
            );

            stream.write_all(response.as_bytes()).unwrap();
        }
    });

    (format!("http://{address}/index.html"), server)
}

fn find_test_element_by_id(document: &crate::Document, wanted: &str) -> Option<crate::NodeId> {
    fn visit(document: &crate::Document, id: crate::NodeId, wanted: &str) -> Option<crate::NodeId> {
        if document.get_attribute(id, "id").ok().flatten() == Some(wanted) {
            return Some(id);
        }

        let node = document.get(id)?;
        for child in node.children() {
            if let Some(found) = visit(document, *child, wanted) {
                return Some(found);
            }
        }

        None
    }

    visit(document, document.root(), wanted)
}

fn session_element_id(session: &KatzBrowserSession, id: &str) -> NodeId {
    let runtime = session.runtime().expect("active runtime");
    let document = runtime.document();
    find_test_element_by_id(&document, id).expect("fixture element")
}

fn input_node_center(layout: &LayoutTree, node: NodeId) -> (f64, f64) {
    let layout_box = layout.get(node).expect("node layout");
    let rect = layout_box
        .fragments
        .first()
        .unwrap_or(&layout_box.border_box);

    (
        (rect.x + rect.width / 2.0) as f64,
        (rect.y + rect.height / 2.0) as f64,
    )
}

fn input_mouse(x: f64, y: f64, button: i16, buttons: u16) -> MouseEventData {
    MouseEventData {
        client_x: x,
        client_y: y,
        button,
        buttons,
        shift_key: false,
        ctrl_key: false,
        alt_key: false,
        meta_key: false,
    }
}

fn input_keyboard(key: &str, code: &str, repeat: bool) -> KeyboardEventData {
    KeyboardEventData {
        key: key.to_owned(),
        code: code.to_owned(),
        repeat,
        shift_key: false,
        ctrl_key: false,
        alt_key: false,
        meta_key: false,
    }
}

fn input_test_layout(session: &mut KatzBrowserSession) -> (LayoutTree, ComputedStyles) {
    let styled = session
        .layout_for_media_with_styles(
            LayoutOptions::new(800.0).with_viewport_height(600.0),
            MediaContext {
                media_type: MediaType::Screen,
                viewport_width_px: Some(800),
            },
        )
        .unwrap();

    (styled.layout, styled.styles)
}

#[test]
fn renderer_input_dispatcher_commits_text_and_applies_editing_keys() {
    let html = r#"
        <!doctype html>
        <html><body>
          <input id="field" value="old">
        </body></html>
    "#;

    let (start_url, server) = start_local_click_server(vec![("/index.html", html)], 1);
    let mut session = KatzBrowserSession::new().unwrap();
    session.navigate(&start_url).unwrap();

    let field = session_element_id(&session, "field");
    session.runtime_mut().unwrap().focus_element(field).unwrap();

    let mut dispatcher = RendererInputDispatcher::default();
    dispatcher.sync_text_control_focus(&session, Some(field));

    assert!(dispatcher.text_input(&mut session, "new").unwrap());
    assert_eq!(
        page_text_control_value(&session, field).unwrap().0,
        "oldnew",
    );

    let mut select_all = input_keyboard("a", "KeyA", false);
    select_all.ctrl_key = true;
    dispatcher
        .keyboard_event(&mut session, true, select_all.clone())
        .unwrap();
    dispatcher
        .keyboard_event(&mut session, false, select_all)
        .unwrap();

    assert!(dispatcher.text_input(&mut session, "value").unwrap());
    assert_eq!(page_text_control_value(&session, field).unwrap().0, "value",);

    let backspace = input_keyboard("Backspace", "Backspace", false);
    dispatcher
        .keyboard_event(&mut session, true, backspace.clone())
        .unwrap();
    dispatcher
        .keyboard_event(&mut session, false, backspace)
        .unwrap();

    assert_eq!(page_text_control_value(&session, field).unwrap().0, "valu",);

    server.join().expect("local test server");
}

#[test]
fn renderer_input_dispatcher_wheel_scrolls_nested_then_page() {
    let html = r#"
        <!doctype html>
        <html><head><style>
          #scroller { width: 180px; height: 100px; overflow: auto; }
          #inner { width: 420px; height: 700px; }
          #tail { height: 1400px; }
        </style></head>
        <body>
          <div id="scroller"><div id="inner">Scrollable content</div></div>
          <div id="tail">Page content</div>
        </body></html>
    "#;

    let (start_url, server) = start_local_click_server(vec![("/index.html", html)], 1);
    let mut session = KatzBrowserSession::new().unwrap();
    session.navigate(&start_url).unwrap();

    let scroller = session_element_id(&session, "scroller");
    let (layout, styles) = input_test_layout(&mut session);
    let container = layout
        .scroll_containers(&styles)
        .into_iter()
        .find(|container| container.node_index == scroller.index())
        .expect("nested scroll container");
    assert!(container.max_scroll_y > 100.0);

    let pointer_x = (container.scrollport.x + 8.0) as f64;
    let pointer_y = (container.scrollport.y + 8.0) as f64;

    let mut dispatcher = RendererInputDispatcher::default();
    assert!(dispatcher.scroll_wheel(&layout, &styles, 600.0, pointer_x, pointer_y, 0.0, 80.0,));

    let nested_offset = dispatcher
        .scroll_offsets()
        .get(&scroller.index())
        .expect("nested scroll offset");
    assert!((nested_offset.y - 80.0).abs() < 0.01);
    assert_eq!(dispatcher.page_scroll_y(), 0.0);

    assert!(dispatcher.scroll_wheel(
        &layout,
        &styles,
        600.0,
        pointer_x,
        pointer_y,
        0.0,
        container.max_scroll_y + 50.0,
    ));

    let nested_offset = dispatcher
        .scroll_offsets()
        .get(&scroller.index())
        .expect("nested scroll offset");
    assert!((nested_offset.y - container.max_scroll_y).abs() < 0.01);
    assert!(dispatcher.page_scroll_y() > 0.0);

    server.join().expect("local test server");
}

#[test]
fn renderer_input_dispatcher_moves_and_activates_nested_link() {
    let index = r#"
        <!doctype html>
        <html><body>
          <a id="link" href="/destination.html">
            <span id="left">Left</span>
            <span id="right">Right</span>
          </a>
        </body></html>
    "#;

    let (start_url, server) = start_local_click_server(vec![("/index.html", index)], 1);

    let mut session = KatzBrowserSession::new().unwrap();
    session.navigate(&start_url).unwrap();

    session
        .evaluate(
            r#"
        let eventLog = "";
        let link = document.getElementById("link");
        let left = document.getElementById("left");

        left.addEventListener("mousemove", function() {
            eventLog = eventLog + "move,";
        });
        link.addEventListener("mousedown", function() {
            eventLog = eventLog + "down,";
        });
        link.addEventListener("mouseup", function() {
            eventLog = eventLog + "up,";
        });
        link.addEventListener("click", function() {
            eventLog = eventLog + "click,";
        });
        "#,
        )
        .unwrap();

    let (layout, styles) = input_test_layout(&mut session);
    let left = session_element_id(&session, "left");
    let right = session_element_id(&session, "right");
    let (left_x, left_y) = input_node_center(&layout, left);
    let (right_x, right_y) = input_node_center(&layout, right);

    let mut dispatcher = RendererInputDispatcher::default();

    dispatcher
        .pointer_move(
            &mut session,
            &styles,
            &layout,
            input_mouse(left_x, left_y, -1, 0),
        )
        .unwrap();

    dispatcher
        .mouse_button(
            &mut session,
            &styles,
            &layout,
            true,
            input_mouse(left_x, left_y, 0, 1),
        )
        .unwrap();

    let destination = dispatcher
        .mouse_button(
            &mut session,
            &styles,
            &layout,
            false,
            input_mouse(right_x, right_y, 0, 0),
        )
        .unwrap()
        .expect("nested link click should resolve to its anchor");

    assert!(
        destination.ends_with("/destination.html"),
        "unexpected destination: {destination}"
    );
    assert_eq!(
        session.evaluate("eventLog").unwrap(),
        JsValue::String("move,down,up,click,".into())
    );

    server.join().expect("local test server");
}

#[test]
fn renderer_input_dispatcher_cancelled_press_sends_mouseup_without_click() {
    let index = r#"
        <!doctype html>
        <html><body>
          <a id="link" href="/destination.html"><span id="hit">Open</span></a>
        </body></html>
    "#;

    let (start_url, server) = start_local_click_server(vec![("/index.html", index)], 1);

    let mut session = KatzBrowserSession::new().unwrap();
    session.navigate(&start_url).unwrap();

    session
        .evaluate(
            r#"
        let eventLog = "";
        const link = document.getElementById("link");
        link.addEventListener("mousedown", function() {
            eventLog = eventLog + "down,";
        });
        link.addEventListener("mouseup", function() {
            eventLog = eventLog + "up,";
        });
        link.addEventListener("click", function() {
            eventLog = eventLog + "click,";
        });
        "#,
        )
        .unwrap();

    let (layout, styles) = input_test_layout(&mut session);
    let hit = session_element_id(&session, "hit");
    let (x, y) = input_node_center(&layout, hit);
    let mut dispatcher = RendererInputDispatcher::default();

    dispatcher
        .mouse_button(
            &mut session,
            &styles,
            &layout,
            true,
            input_mouse(x, y, 0, 1),
        )
        .unwrap();

    dispatcher
        .dispatch_cancelled_mouse_press(&mut session, input_mouse(x, y, 0, 0))
        .unwrap();

    assert_eq!(
        session.evaluate("eventLog").unwrap(),
        JsValue::String("down,up,".into())
    );
    assert_eq!(
        dispatcher.mouse_down_target, None,
        "cancellation must clear the pending press target"
    );

    server.join().expect("local test server");
}

#[test]
fn multitouch_cancels_dom_press_without_click_and_suppresses_activation() {
    let index = r#"
        <!doctype html>
        <html><body>
          <a id="link" href="/destination.html"><span id="hit">Open</span></a>
        </body></html>
    "#;

    let (start_url, server) = start_local_click_server(vec![("/index.html", index)], 1);
    let mut session = KatzBrowserSession::new().unwrap();
    session.navigate(&start_url).unwrap();

    session
        .evaluate(
            r#"
        let eventLog = "";
        const link = document.getElementById("link");
        link.addEventListener("mousedown", function() { eventLog += "down,"; });
        link.addEventListener("mouseup", function() { eventLog += "up,"; });
        link.addEventListener("click", function() { eventLog += "click,"; });
        "#,
        )
        .unwrap();

    let (layout, styles) = input_test_layout(&mut session);
    let hit = session_element_id(&session, "hit");
    let (x, y) = input_node_center(&layout, hit);

    let mut dispatcher = RendererInputDispatcher::default();
    let mut touch = TouchInputState::default();

    assert_eq!(touch.start(1, x, y), TouchStartOutcome::Started);

    dispatcher
        .mouse_button(
            &mut session,
            &styles,
            &layout,
            true,
            input_mouse(x, y, 0, 1),
        )
        .unwrap();

    let (cancel_x, cancel_y) = match touch.start(2, x + 20.0, y + 20.0) {
        TouchStartOutcome::CancelPress { cancel_x, cancel_y } => (cancel_x, cancel_y),
        other => panic!("expected second finger to cancel press, got {other:?}"),
    };

    dispatcher
        .dispatch_cancelled_mouse_press(&mut session, input_mouse(cancel_x, cancel_y, 0, 0))
        .unwrap();

    assert_eq!(
        session.evaluate("eventLog").unwrap(),
        JsValue::String("down,up,".into()),
        "multi-touch cancellation must release the original press without click",
    );
    assert_eq!(dispatcher.mouse_down_target, None);

    assert_eq!(touch.move_to(1, x + 40.0, y + 40.0), None);
    assert_eq!(
        touch.start(3, x + 60.0, y + 60.0),
        TouchStartOutcome::Suppressed
    );
    assert_eq!(touch.end(1), TouchEndOutcome::Suppressed);
    assert_eq!(touch.end(2), TouchEndOutcome::Suppressed);
    assert_eq!(touch.end(3), TouchEndOutcome::Suppressed);

    assert_eq!(
        touch.start(4, x, y),
        TouchStartOutcome::Started,
        "a new tap is accepted after every finger has lifted",
    );

    assert_eq!(
        session.evaluate("eventLog").unwrap(),
        JsValue::String("down,up,".into()),
    );

    server.join().expect("local test server");
}

#[test]
fn content_drag_cancels_dom_press_once_and_keeps_reporting_scroll_deltas() {
    let index = r#"
        <!doctype html>
        <html><body>
          <a id="link" href="/destination.html"><span id="hit">Open</span></a>
        </body></html>
    "#;

    let (start_url, server) = start_local_click_server(vec![("/index.html", index)], 1);
    let mut session = KatzBrowserSession::new().unwrap();
    session.navigate(&start_url).unwrap();

    session
        .evaluate(
            r#"
        let eventLog = "";
        const link = document.getElementById("link");
        link.addEventListener("mousedown", function() { eventLog += "down,"; });
        link.addEventListener("mouseup", function() { eventLog += "up,"; });
        link.addEventListener("click", function() { eventLog += "click,"; });
        "#,
        )
        .unwrap();

    let (layout, styles) = input_test_layout(&mut session);
    let hit = session_element_id(&session, "hit");
    let (x, y) = input_node_center(&layout, hit);

    let mut dispatcher = RendererInputDispatcher::default();
    let mut touch = TouchInputState::default();

    assert_eq!(touch.start(7, x, y), TouchStartOutcome::Started);

    dispatcher
        .mouse_button(
            &mut session,
            &styles,
            &layout,
            true,
            input_mouse(x, y, 0, 1),
        )
        .unwrap();

    let below_threshold = touch.move_to(7, x + 4.0, y + 3.0).unwrap();
    assert_eq!(below_threshold.delta, None);

    let threshold = touch.move_to(7, x + 6.0, y + 8.0).unwrap();
    assert_eq!(threshold.delta, Some((-6.0, -8.0)));

    dispatcher
        .dispatch_cancelled_mouse_press(&mut session, input_mouse(x + 6.0, y + 8.0, 0, 0))
        .unwrap();

    let after_cancellation = touch.move_to(7, x + 10.0, y + 5.0).unwrap();
    assert_eq!(after_cancellation.delta, Some((-4.0, 3.0)));

    match touch.end(7) {
        TouchEndOutcome::Completed(gesture) => assert!(gesture.dragging),
        other => panic!("expected completed content drag, got {other:?}"),
    }

    assert_eq!(
        session.evaluate("eventLog").unwrap(),
        JsValue::String("down,up,".into()),
        "a drag must not synthesize click or dispatch a second release",
    );
    assert_eq!(dispatcher.mouse_down_target, None);

    server.join().expect("local test server");
}

#[test]
fn renderer_input_dispatcher_non_primary_button_does_not_click_or_focus() {
    let index = r#"
        <!doctype html>
        <html><body>
          <a id="link" href="/destination.html"><span id="hit">Open</span></a>
        </body></html>
    "#;

    let (start_url, server) = start_local_click_server(vec![("/index.html", index)], 1);

    let mut session = KatzBrowserSession::new().unwrap();
    session.navigate(&start_url).unwrap();

    session
        .evaluate(
            r#"
        let eventLog = "";
        let link = document.getElementById("link");
        link.addEventListener("mousedown", function() {
            eventLog = eventLog + "down,";
        });
        link.addEventListener("mouseup", function() {
            eventLog = eventLog + "up,";
        });
        link.addEventListener("click", function() {
            eventLog = eventLog + "click,";
        });
        "#,
        )
        .unwrap();

    let (layout, styles) = input_test_layout(&mut session);
    let hit = session_element_id(&session, "hit");
    let (x, y) = input_node_center(&layout, hit);
    let mut dispatcher = RendererInputDispatcher::default();

    dispatcher
        .mouse_button(
            &mut session,
            &styles,
            &layout,
            true,
            input_mouse(x, y, 2, 2),
        )
        .unwrap();

    let destination = dispatcher
        .mouse_button(
            &mut session,
            &styles,
            &layout,
            false,
            input_mouse(x, y, 2, 0),
        )
        .unwrap();

    assert_eq!(destination, None);
    assert_eq!(
        session.evaluate("eventLog").unwrap(),
        JsValue::String("down,up,".into())
    );
    assert_eq!(
        focused_element(&session),
        None,
        "a non-primary click must not change focus"
    );

    server.join().expect("local test server");
}

#[test]
fn renderer_input_dispatcher_respects_canceled_click() {
    let index = r#"
        <!doctype html>
        <html><body>
          <a id="link" href="/destination.html"><span id="hit">Open</span></a>
        </body></html>
    "#;

    let (start_url, server) = start_local_click_server(vec![("/index.html", index)], 1);

    let mut session = KatzBrowserSession::new().unwrap();
    session.navigate(&start_url).unwrap();

    session
        .evaluate(
            r#"
        let clickCount = 0;
        document.getElementById("link").addEventListener("click", function(event) {
            clickCount = clickCount + 1;
            event.preventDefault();
        });
        "#,
        )
        .unwrap();

    let (layout, styles) = input_test_layout(&mut session);
    let hit = session_element_id(&session, "hit");
    let (x, y) = input_node_center(&layout, hit);
    let mut dispatcher = RendererInputDispatcher::default();

    dispatcher
        .mouse_button(
            &mut session,
            &styles,
            &layout,
            true,
            input_mouse(x, y, 0, 1),
        )
        .unwrap();

    let destination = dispatcher
        .mouse_button(
            &mut session,
            &styles,
            &layout,
            false,
            input_mouse(x, y, 0, 0),
        )
        .unwrap();

    assert_eq!(destination, None);
    assert_eq!(
        session.evaluate("clickCount").unwrap(),
        JsValue::Number(1.0)
    );

    server.join().expect("local test server");
}

#[test]
fn renderer_input_dispatcher_applies_keyboard_focus_and_scroll_defaults() {
    let html = r#"
        <!doctype html>
        <html><body>
          <button id="first">First</button>
          <button id="second">Second</button>
          <button id="blocked">Blocked</button>
          <div style="height: 1500px">Tall page</div>
        </body></html>
    "#;

    let (start_url, server) = start_local_click_server(vec![("/index.html", html)], 1);
    let mut session = KatzBrowserSession::new().unwrap();
    session.navigate(&start_url).unwrap();

    session
        .evaluate(
            r#"
        document.getElementById("blocked").addEventListener("keydown", function(event) {
            event.preventDefault();
        });
        "#,
        )
        .unwrap();

    let (layout, styles) = input_test_layout(&mut session);
    let viewport = Rect {
        x: 0.0,
        y: 0.0,
        width: 800.0,
        height: 600.0,
    };
    let mut dispatcher = RendererInputDispatcher::default();

    let first = session_element_id(&session, "first");
    let second = session_element_id(&session, "second");
    let blocked = session_element_id(&session, "blocked");

    session.runtime_mut().unwrap().focus_element(first).unwrap();

    dispatcher
        .keyboard_event_with_layout(
            &mut session,
            &layout,
            &styles,
            viewport,
            0.0,
            -1.0,
            true,
            input_keyboard("Tab", "Tab", false),
        )
        .unwrap();

    assert_eq!(focused_element(&session), Some(second));

    dispatcher
        .keyboard_event_with_layout(
            &mut session,
            &layout,
            &styles,
            viewport,
            0.0,
            -1.0,
            true,
            input_keyboard("ArrowDown", "ArrowDown", false),
        )
        .unwrap();

    assert!((dispatcher.page_scroll_y() - 48.0).abs() < 0.01);

    session
        .runtime_mut()
        .unwrap()
        .focus_element(blocked)
        .unwrap();

    dispatcher
        .keyboard_event_with_layout(
            &mut session,
            &layout,
            &styles,
            viewport,
            0.0,
            -1.0,
            true,
            input_keyboard("ArrowDown", "ArrowDown", false),
        )
        .unwrap();

    assert!(
        (dispatcher.page_scroll_y() - 48.0).abs() < 0.01,
        "preventDefault must suppress keyboard scrolling",
    );

    session.runtime_mut().unwrap().focus_element(first).unwrap();

    dispatcher
        .keyboard_event_with_layout(
            &mut session,
            &layout,
            &styles,
            viewport,
            0.0,
            -1.0,
            true,
            input_keyboard("End", "End", false),
        )
        .unwrap();

    let max_scroll = (layout.document_height - viewport.height).max(0.0);
    assert!((dispatcher.page_scroll_y() - max_scroll).abs() < 0.01);

    server.join().expect("local test server");
}

#[test]
fn renderer_input_dispatcher_keyboard_enter_and_space_activation() {
    let index = r#"
        <!doctype html>
        <html><body>
          <a id="link" href="/destination.html">Open link</a>
          <button id="button">Activate button</button>
        </body></html>
    "#;

    let (start_url, server) = start_local_click_server(vec![("/index.html", index)], 1);
    let mut session = KatzBrowserSession::new().unwrap();
    session.navigate(&start_url).unwrap();

    session
        .evaluate(
            r#"
        let keyboardLog = "";
        let buttonClicks = 0;
        let link = document.getElementById("link");
        let button = document.getElementById("button");

        link.addEventListener("keydown", function() {
            keyboardLog = keyboardLog + "link-down,";
        });
        link.addEventListener("keyup", function() {
            keyboardLog = keyboardLog + "link-up,";
        });
        link.addEventListener("click", function() {
            keyboardLog = keyboardLog + "link-click,";
        });
        button.addEventListener("keydown", function() {
            keyboardLog = keyboardLog + "button-down,";
        });
        button.addEventListener("keyup", function() {
            keyboardLog = keyboardLog + "button-up,";
        });
        button.addEventListener("click", function() {
            buttonClicks = buttonClicks + 1;
            keyboardLog = keyboardLog + "button-click,";
        });
        "#,
        )
        .unwrap();

    let mut dispatcher = RendererInputDispatcher::default();
    let link = session_element_id(&session, "link");
    session.runtime_mut().unwrap().focus_element(link).unwrap();

    let destination = dispatcher
        .keyboard_event(&mut session, true, input_keyboard("Enter", "Enter", false))
        .unwrap()
        .expect("Enter should activate the focused link");

    assert!(destination.ends_with("/destination.html"));

    assert_eq!(
        dispatcher
            .keyboard_event(&mut session, false, input_keyboard("Enter", "Enter", false))
            .unwrap(),
        None,
    );

    let button = session_element_id(&session, "button");
    session
        .runtime_mut()
        .unwrap()
        .focus_element(button)
        .unwrap();

    dispatcher
        .keyboard_event(&mut session, true, input_keyboard(" ", "Space", false))
        .unwrap();

    assert_eq!(
        session.evaluate("buttonClicks").unwrap(),
        JsValue::Number(0.0),
        "Space must wait for keyup before activation",
    );

    dispatcher
        .keyboard_event(&mut session, false, input_keyboard(" ", "Space", false))
        .unwrap();

    assert_eq!(
        session.evaluate("buttonClicks").unwrap(),
        JsValue::Number(1.0),
    );
    assert_eq!(
        session.evaluate("keyboardLog").unwrap(),
        JsValue::String("link-down,link-click,link-up,button-down,button-up,button-click,".into()),
    );

    server.join().expect("local test server");
}

#[test]
fn renderer_input_dispatcher_keyboard_suppresses_repeats_and_canceled_activation() {
    let index = r#"
        <!doctype html>
        <html><body>
          <button id="button">Repeat test</button>
          <button id="blocked">Canceled test</button>
        </body></html>
    "#;

    let (start_url, server) = start_local_click_server(vec![("/index.html", index)], 1);
    let mut session = KatzBrowserSession::new().unwrap();
    session.navigate(&start_url).unwrap();

    session
        .evaluate(
            r#"
        let buttonClicks = 0;
        let blockedClicks = 0;

        document.getElementById("button").addEventListener("click", function() {
            buttonClicks = buttonClicks + 1;
        });
        document.getElementById("blocked").addEventListener("keydown", function(event) {
            event.preventDefault();
        });
        document.getElementById("blocked").addEventListener("click", function() {
            blockedClicks = blockedClicks + 1;
        });
        "#,
        )
        .unwrap();

    let mut dispatcher = RendererInputDispatcher::default();
    let button = session_element_id(&session, "button");
    session
        .runtime_mut()
        .unwrap()
        .focus_element(button)
        .unwrap();

    dispatcher
        .keyboard_event(&mut session, true, input_keyboard("Enter", "Enter", false))
        .unwrap();
    dispatcher
        .keyboard_event(&mut session, true, input_keyboard("Enter", "Enter", true))
        .unwrap();
    dispatcher
        .keyboard_event(&mut session, false, input_keyboard("Enter", "Enter", false))
        .unwrap();

    assert_eq!(
        session.evaluate("buttonClicks").unwrap(),
        JsValue::Number(1.0),
        "repeated Enter keydown must not activate twice",
    );

    let blocked = session_element_id(&session, "blocked");
    session
        .runtime_mut()
        .unwrap()
        .focus_element(blocked)
        .unwrap();

    dispatcher
        .keyboard_event(&mut session, true, input_keyboard(" ", "Space", false))
        .unwrap();
    dispatcher
        .keyboard_event(&mut session, true, input_keyboard(" ", "Space", true))
        .unwrap();
    dispatcher
        .keyboard_event(&mut session, false, input_keyboard(" ", "Space", false))
        .unwrap();

    assert_eq!(
        session.evaluate("blockedClicks").unwrap(),
        JsValue::Number(0.0),
        "canceled Space keydown must suppress activation",
    );

    server.join().expect("local test server");
}
