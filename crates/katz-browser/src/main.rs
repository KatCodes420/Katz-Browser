use std::{
    collections::BTreeMap,
    env,
    error::Error,
    io::{self, IsTerminal, Write},
    thread,
    time::{Duration, Instant},
};

use katz_browser::KatzBrowserSession;
use katz_core::ScriptExecutionReport;
use katz_css::{MediaContext, MediaType};
use katz_layout::{LayoutFragment, LayoutOptions, LayoutTree};

#[cfg(test)]
use katz_css::{ComputedStyles, compute_styles};
#[cfg(test)]
use katz_dom::{Document, NodeId, NodeKind};

const DEFAULT_WAIT_MS: u64 = 1_000;
const MAX_WAIT_MS: u64 = 60_000;

fn main() {
    if let Err(error) = run() {
        eprintln!("katz-browser: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    let arguments: Vec<String> = env::args().skip(1).collect();
    let mut address: Option<String> = None;
    let mut wait_ms = DEFAULT_WAIT_MS;
    let mut media_type = MediaType::Screen;
    let mut viewport_width_px: Option<u32> = None;

    let mut index = 0;
    while index < arguments.len() {
        match arguments[index].as_str() {
            "--help" | "-h" => {
                print_help();
                return Ok(());
            }
            "--media" => {
                let value = arguments.get(index + 1).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "--media requires either screen or print",
                    )
                })?;

                media_type = match value.to_ascii_lowercase().as_str() {
                    "screen" => MediaType::Screen,
                    "print" => MediaType::Print,
                    _ => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "--media must be either screen or print",
                        )
                        .into());
                    }
                };
                index += 2;
            }
            "--viewport-width" => {
                let value = arguments.get(index + 1).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "--viewport-width requires a pixel width",
                    )
                })?;

                viewport_width_px = Some(value.parse::<u32>()?);
                index += 2;
            }
            "--wait-ms" => {
                let value = arguments.get(index + 1).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "--wait-ms requires a number of milliseconds",
                    )
                })?;

                wait_ms = value.parse::<u64>()?;
                index += 2;
            }
            argument if argument.starts_with('-') => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("Unknown option: {argument}. Use --help for usage."),
                )
                .into());
            }
            argument => {
                if address.replace(argument.to_owned()).is_some() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "Only one navigation URL may be supplied.",
                    )
                    .into());
                }
                index += 1;
            }
        }
    }

    if wait_ms > MAX_WAIT_MS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("--wait-ms must not exceed {MAX_WAIT_MS}"),
        )
        .into());
    }

    let address = address.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "A URL is required. Use --help for usage.",
        )
    })?;

    eprintln!("Navigating to {address}");

    let mut session = KatzBrowserSession::new()?;
    let navigation = session.navigate(&address)?;

    eprintln!("Loaded {}", navigation.final_url);
    print_script_report("Navigation scripts", &navigation.scripts);

    // Async scripts are independent of navigation. Give the worker pool a
    // bounded period to finish requests while pumping completions on this
    // runtime-owning thread.
    let deadline = Instant::now() + Duration::from_millis(wait_ms);

    while Instant::now() < deadline {
        pump_session(&mut session);
        thread::sleep(Duration::from_millis(10));
    }

    // One final pump catches completions received at the end of the window.
    pump_session(&mut session);

    let layout_width_px = viewport_width_px.unwrap_or(800);
    if layout_width_px == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--viewport-width must be greater than zero",
        )
        .into());
    }

    let media_context = MediaContext {
        media_type,
        viewport_width_px: Some(layout_width_px),
    };

    // The first layout discovers visible @font-face resources and schedules
    // their asynchronous downloads.
    let (mut layout, stylesheet_report) =
        session.layout_for_media(LayoutOptions::new(layout_width_px as f32), media_context)?;

    eprintln!(
        "Stylesheets: {} discovered, {} loaded, {} skipped",
        stylesheet_report.discovered, stylesheet_report.loaded, stylesheet_report.skipped
    );
    for error in &stylesheet_report.errors {
        eprintln!("Stylesheet warning: {error}");
    }

    let font_report = &stylesheet_report.fonts;
    eprintln!(
        "Web fonts: {} discovered, {} loaded, {} cached, {} pending, {} unused, {} skipped",
        font_report.discovered,
        font_report.loaded,
        font_report.cache_hits,
        font_report.pending,
        font_report.unused,
        font_report.skipped
    );
    for error in &font_report.errors {
        eprintln!("Font warning: {error}");
    }

    // Show the fallback layout immediately in an interactive terminal.
    // Replacements are drawn as soon as asynchronous fonts become usable.
    // Redirected output remains plain text and receives only the final page.
    let live_terminal = io::stdout().is_terminal();

    if live_terminal {
        write_layout_to_terminal(&layout, false)?;
    }

    if font_report.pending > 0 {
        wait_for_web_fonts(
            &session,
            &mut layout,
            font_report.pending,
            wait_ms,
            live_terminal,
        )?;
    }

    eprintln!(
        "Layout: {} text fragments, {:.1}px document height",
        layout.fragments().len(),
        layout.document_height
    );

    if !live_terminal {
        let page_text = render_layout_text(&layout);
        if !page_text.is_empty() {
            println!("{page_text}");
        }
    }

    Ok(())
}

#[cfg(test)]
fn extract_document_text(document: &Document) -> String {
    let styles = compute_styles(document);
    extract_document_text_with_styles(document, &styles)
}

#[cfg(test)]
fn extract_document_text_with_styles(document: &Document, styles: &ComputedStyles) -> String {
    let Some(body_id) = find_body(document, document.root()) else {
        return String::new();
    };

    let mut raw = String::new();
    append_visible_text(document, body_id, styles, &mut raw);

    raw.lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(
            "
",
        )
}

#[cfg(test)]
fn find_body(document: &Document, id: NodeId) -> Option<NodeId> {
    let node = document.get(id)?;

    if let NodeKind::Element(element) = node.kind() {
        if element.tag_name.eq_ignore_ascii_case("body") {
            return Some(id);
        }
    }

    for child in node.children() {
        if let Some(body_id) = find_body(document, *child) {
            return Some(body_id);
        }
    }

    None
}

#[cfg(test)]
fn append_visible_text(
    document: &Document,
    id: NodeId,
    styles: &katz_css::ComputedStyles,
    output: &mut String,
) {
    let Some(node) = document.get(id) else {
        return;
    };

    // display:none and the HTML hidden attribute suppress the entire subtree.
    // visibility:hidden is checked on individual nodes so descendants may
    // explicitly restore visibility.
    if !styles.is_displayed(document, id) {
        return;
    }

    match node.kind() {
        NodeKind::Text(text) => {
            if styles.is_visible(document, id) {
                output.push_str(text);
            }
        }

        NodeKind::Element(element) => {
            let tag = element.tag_name.to_ascii_lowercase();

            if matches!(tag.as_str(), "script" | "style" | "template" | "noscript") {
                return;
            }

            if tag == "br" || tag == "hr" {
                if styles.is_visible(document, id) && !output.is_empty() && !output.ends_with('\n')
                {
                    output.push('\n');
                }
                return;
            }

            let default_block = matches!(
                tag.as_str(),
                "address"
                    | "article"
                    | "aside"
                    | "blockquote"
                    | "div"
                    | "dl"
                    | "dt"
                    | "dd"
                    | "fieldset"
                    | "figcaption"
                    | "figure"
                    | "footer"
                    | "form"
                    | "h1"
                    | "h2"
                    | "h3"
                    | "h4"
                    | "h5"
                    | "h6"
                    | "header"
                    | "li"
                    | "main"
                    | "nav"
                    | "ol"
                    | "p"
                    | "pre"
                    | "section"
                    | "table"
                    | "tbody"
                    | "td"
                    | "tfoot"
                    | "th"
                    | "thead"
                    | "tr"
                    | "ul"
            );

            let block = match styles.get(id).and_then(|style| style.display()) {
                Some(display) => matches!(
                    display.trim().to_ascii_lowercase().as_str(),
                    "block"
                        | "flow-root"
                        | "flex"
                        | "grid"
                        | "list-item"
                        | "table"
                        | "table-row"
                        | "table-cell"
                        | "table-caption"
                        | "table-header-group"
                        | "table-footer-group"
                ),
                None => default_block,
            };

            if block && !output.is_empty() && !output.ends_with('\n') {
                output.push('\n');
            }

            for child in node.children() {
                append_visible_text(document, *child, styles, output);
            }

            if block && !output.ends_with('\n') {
                output.push('\n');
            }
        }

        NodeKind::Document | NodeKind::DocumentFragment => {
            for child in node.children() {
                append_visible_text(document, *child, styles, output);
            }
        }

        NodeKind::DocumentType { .. }
        | NodeKind::Comment(_)
        | NodeKind::ProcessingInstruction { .. } => {}
    }
}

fn pump_session(session: &mut KatzBrowserSession) {
    let async_report = session.process_async_script_completions();
    if has_activity(&async_report) {
        print_script_report("Async scripts", &async_report);
    }

    let dynamic_report = session.take_dynamic_script_report();
    if has_activity(&dynamic_report) {
        print_script_report("Dynamic scripts", &dynamic_report);
    }
}

/// Wait for pending web fonts while installing every replacement layout.
fn wait_for_web_fonts(
    session: &KatzBrowserSession,
    layout: &mut LayoutTree,
    pending_faces: usize,
    wait_ms: u64,
    live_terminal: bool,
) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_millis(wait_ms);
    let mut remaining = pending_faces;

    loop {
        let completion = session.process_async_font_completions();
        remaining = remaining.saturating_sub(completion.completed);

        if completion.completed > 0 {
            eprintln!(
                "Web fonts completed: {}, loaded: {}, failed: {}, pending faces: {}",
                completion.completed, completion.loaded, completion.failed, remaining
            );
        }

        for error in &completion.errors {
            eprintln!("Font loading error: {error}");
        }

        for error in &completion.reflow_errors {
            eprintln!("Font reflow error: {error}");
        }

        if completion.reflowed {
            match session.take_reflowed_layout() {
                Some(reflowed) => {
                    *layout = reflowed.layout;
                    eprintln!(
                        "Layout refreshed after web-font completion: {} fragments, {:.1}px document height",
                        layout.fragments().len(),
                        layout.document_height
                    );

                    if live_terminal {
                        write_layout_to_terminal(layout, true)?;
                    }
                }
                None => {
                    eprintln!(
                        "Warning: font completion reported a reflow, but no replacement layout was available"
                    );
                }
            }
        }

        if remaining == 0 || Instant::now() >= deadline {
            break;
        }

        thread::sleep(Duration::from_millis(10));
    }

    Ok(())
}

/// Draw the current layout to standard output.
fn write_layout_to_terminal(layout: &LayoutTree, clear_screen: bool) -> io::Result<()> {
    let stdout = io::stdout();
    let mut output = stdout.lock();
    write_layout_to_writer(layout, clear_screen, &mut output)
}

/// Shared output implementation, also used to test redraw behavior.
fn write_layout_to_writer<W: Write>(
    layout: &LayoutTree,
    clear_screen: bool,
    output: &mut W,
) -> io::Result<()> {
    if clear_screen {
        output.write_all(b"\x1B[2J\x1B[H")?;
    }

    let rendered = render_layout_text(layout);
    if !rendered.is_empty() {
        writeln!(output, "{rendered}")?;
    }

    output.flush()
}

/// Render positioned layout fragments as approximate terminal cells.
///
/// One terminal column represents eight CSS pixels and one terminal row
/// represents twenty CSS pixels. This preserves the layout engine's line
/// breaks and approximate indentation, not graphical font appearance.
fn render_layout_text(layout: &LayoutTree) -> String {
    const CELL_WIDTH_PX: f32 = 8.0;
    const ROW_HEIGHT_PX: f32 = 20.0;
    const MAX_BLANK_ROWS: usize = 100;

    let mut rows: BTreeMap<usize, Vec<&LayoutFragment>> = BTreeMap::new();

    for fragment in layout.fragments() {
        if !fragment.rect.x.is_finite() || !fragment.rect.y.is_finite() {
            continue;
        }

        let row = (fragment.rect.y.max(0.0) / ROW_HEIGHT_PX).round() as usize;
        rows.entry(row).or_default().push(fragment);
    }

    let mut output_lines = Vec::new();
    let mut previous_row: Option<usize> = None;

    for (row, mut fragments) in rows {
        if let Some(previous) = previous_row {
            let blank_rows = row.saturating_sub(previous).saturating_sub(1);
            output_lines.extend(std::iter::repeat_n(
                String::new(),
                blank_rows.min(MAX_BLANK_ROWS),
            ));
        }

        fragments.sort_by(|left, right| left.rect.x.total_cmp(&right.rect.x));

        let mut line = String::new();
        let mut previous_right: Option<f32> = None;

        for fragment in fragments {
            if fragment.text.is_empty() {
                continue;
            }

            let spaces = match previous_right {
                Some(right) => {
                    let gap = (fragment.rect.x - right).max(0.0);
                    if gap < 1.0 {
                        0
                    } else {
                        (gap / CELL_WIDTH_PX).ceil() as usize
                    }
                }
                None => (fragment.rect.x.max(0.0) / CELL_WIDTH_PX).round() as usize,
            };

            line.extend(std::iter::repeat_n(' ', spaces.min(256)));
            line.push_str(&fragment.text);
            previous_right = Some(fragment.rect.x + fragment.rect.width);
        }

        output_lines.push(line.trim_end().to_owned());
        previous_row = Some(row);
    }

    while output_lines.last().is_some_and(String::is_empty) {
        output_lines.pop();
    }

    output_lines.join("\n")
}

fn has_activity(report: &ScriptExecutionReport) -> bool {
    report.discovered > 0 || report.executed > 0 || report.skipped > 0 || !report.errors.is_empty()
}

fn print_script_report(label: &str, report: &ScriptExecutionReport) {
    eprintln!(
        "{label}: {} discovered, {} executed, {} skipped, {} errors",
        report.discovered,
        report.executed,
        report.skipped,
        report.errors.len()
    );

    for error in &report.errors {
        eprintln!("  Script #{}: {:?}", error.script_index, error.error);
    }
}

fn print_help() {
    println!(
        "Katz Browser — text-mode browser host

Usage:
  cargo run -p katz-browser -- [OPTIONS] <URL>

Options:
  --media <TYPE>         CSS media type: screen or print (default: screen)
  --viewport-width <N>   CSS layout and media-query width in pixels (default: 800)
  --wait-ms <N>          Async script/font completion window in milliseconds (default: 1000, max: 60000)
  -h, --help     Show this help

Supported documents:
  UTF-8 HTML over HTTP or HTTPS

Output:
  Visible text is rendered using layout fragment positions and line wrapping.
  Web-font completions can replace the layout before output is written.
  Navigation, layout, and resource diagnostics are written to standard error."
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use katz_core::KatzEngine;

    #[test]
    fn text_extraction_skips_non_visible_content_and_preserves_blocks() {
        let document = KatzEngine::new().parse_html(
            r#"
            <html>
              <head>
                <title>Hidden title</title>
                <style>body { color: red; }</style>
              </head>
              <body>
                <h1>Visible heading</h1>
                <p>First <strong>paragraph</strong></p>
                <script>window.secret = "SCRIPT-SOURCE";</script>
                <template><p>TEMPLATE-SOURCE</p></template>
                <noscript>NOSCRIPT-CONTENT</noscript>
                <p hidden>HIDDEN-CONTENT</p>
                <p>Second paragraph</p>
              </body>
            </html>
            "#,
        );

        assert_eq!(
            extract_document_text(&document),
            "Visible heading\nFirst paragraph\nSecond paragraph"
        );
    }

    #[test]
    fn text_extraction_respects_css_visibility_and_descendant_overrides() {
        let document = KatzEngine::new().parse_html(
            r#"
            <html>
              <head>
                <style>
                  .display-hidden { display: none; }
                  .visibility-hidden { visibility: hidden; }
                  .reveal { visibility: visible; }
                  #inline-hidden { display: none; }
                </style>
              </head>
              <body>
                <p>Visible one</p>
                <p class="display-hidden">DISPLAY-HIDDEN</p>
                <div class="display-hidden">
                  <p>ANCESTOR-HIDDEN</p>
                </div>
                <p class="visibility-hidden">VISIBILITY-HIDDEN</p>
                <div class="visibility-hidden">
                  <span class="reveal">Visible descendant</span>
                </div>
                <p id="inline-hidden">INLINE-HIDDEN</p>
                <p style="visibility: hidden">INLINE-VISIBILITY-HIDDEN</p>
                <p hidden>ATTRIBUTE-HIDDEN</p>
                <p>Visible two</p>
              </body>
            </html>
            "#,
        );

        assert_eq!(
            extract_document_text(&document),
            "Visible one\nVisible descendant\nVisible two"
        );
    }

    #[test]
    fn terminal_renderer_preserves_layout_wrapping_and_text_order() {
        let document =
            KatzEngine::new().parse_html("<html><body><p>alpha beta gamma</p></body></html>");
        let styles = compute_styles(&document);
        let layout = katz_layout::layout_document(&document, &styles, LayoutOptions::new(60.0));

        let rendered = render_layout_text(&layout);
        let words = rendered.split_whitespace().collect::<Vec<_>>();

        assert_eq!(words, vec!["alpha", "beta", "gamma"]);
        assert!(
            rendered.lines().count() >= 2,
            "a narrow viewport should preserve layout line wrapping: {rendered:?}"
        );
    }

    #[test]
    fn terminal_redraw_clears_screen_before_printing_replacement_layout() {
        let document = KatzEngine::new().parse_html("<html><body><p>font ready</p></body></html>");
        let styles = compute_styles(&document);
        let layout = katz_layout::layout_document(&document, &styles, LayoutOptions::new(400.0));

        let mut output = Vec::new();
        write_layout_to_writer(&layout, true, &mut output).unwrap();

        let output = String::from_utf8(output).unwrap();
        assert!(
            output.starts_with("\x1B[2J\x1B[H"),
            "redraw should clear and home the terminal cursor"
        );
        assert!(
            output.contains("font ready"),
            "redraw should print the replacement layout"
        );
    }

    #[test]
    fn text_extraction_returns_empty_when_document_has_no_body() {
        let document = Document::new();
        assert_eq!(extract_document_text(&document), "");
    }
}
