use std::{
    env,
    error::Error,
    io, thread,
    time::{Duration, Instant},
};

use katz_browser::KatzBrowserSession;
use katz_core::ScriptExecutionReport;
use katz_css::{ComputedStyles, MediaContext, MediaType};

#[cfg(test)]
use katz_css::compute_styles;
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

    let (styles, stylesheet_report) = session.computed_styles_for_media(MediaContext {
        media_type,
        viewport_width_px,
    })?;
    eprintln!(
        "Stylesheets: {} discovered, {} loaded, {} skipped",
        stylesheet_report.discovered, stylesheet_report.loaded, stylesheet_report.skipped
    );
    for error in &stylesheet_report.errors {
        eprintln!("Stylesheet warning: {error}");
    }

    let page_text = session
        .runtime()
        .map(|runtime| extract_document_text_with_styles(&runtime.document(), &styles))
        .unwrap_or_default();

    if !page_text.is_empty() {
        println!("{page_text}");
    }

    Ok(())
}

#[cfg(test)]
fn extract_document_text(document: &Document) -> String {
    let styles = compute_styles(document);
    extract_document_text_with_styles(document, &styles)
}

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
  --viewport-width <N>   Viewport width in CSS pixels for media queries
  --wait-ms <N>          Async script completion window in milliseconds (default: 1000, max: 60000)
  -h, --help     Show this help

Supported documents:
  UTF-8 HTML over HTTP or HTTPS

Output:
  document.body.textContent is written to standard output.
  Navigation and script diagnostics are written to standard error."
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
    fn text_extraction_returns_empty_when_document_has_no_body() {
        let document = Document::new();
        assert_eq!(extract_document_text(&document), "");
    }
}
