use std::{env, error::Error, io};

use katz_browser::KatzBrowserSession;
use katz_layout::{FontFace, LayoutOptions};

fn main() {
    if let Err(error) = run() {
        eprintln!("font_layout: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    let arguments = env::args().skip(1).collect::<Vec<_>>();

    if arguments
        .first()
        .is_some_and(|arg| arg == "--help" || arg == "-h")
    {
        print_help();
        return Ok(());
    }

    if !(2..=3).contains(&arguments.len()) {
        print_help();
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Expected a URL, a font file, and optionally a viewport width.",
        )
        .into());
    }

    let address = &arguments[0];
    let font_path = &arguments[1];

    let viewport_width_px = match arguments.get(2) {
        Some(value) => value.parse::<f32>()?,
        None => 1024.0,
    };

    if !viewport_width_px.is_finite() || viewport_width_px <= 0.0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Viewport width must be a positive finite number.",
        )
        .into());
    }

    println!("Loading font: {font_path}");
    let font = FontFace::from_path(font_path)?;

    println!("Font units per em: {}", font.units_per_em());
    println!("Font metrics at 16px: {:?}", font.metrics_at_size(16.0));

    println!("\nCreating browser session...");
    let mut session = KatzBrowserSession::new()?;

    println!("Navigating to: {address}");
    let navigation = session.navigate(address)?;

    println!("Loaded: {}", navigation.final_url);

    println!(
        "\nCalculating layout with viewport width {:.0}px...",
        viewport_width_px
    );

    let (layout, stylesheet_report) =
        session.layout_with_font(LayoutOptions::new(viewport_width_px), &font)?;

    println!(
        "Stylesheets: {} discovered, {} loaded, {} skipped",
        stylesheet_report.discovered, stylesheet_report.loaded, stylesheet_report.skipped
    );

    for error in &stylesheet_report.errors {
        eprintln!("Stylesheet warning: {error}");
    }

    println!("\nLayout results");
    println!("Document height: {:.2}px", layout.document_height);
    println!("Text fragments: {}", layout.fragments().len());
    println!("\nMeasured text:");

    for (index, fragment) in layout.fragments().iter().enumerate() {
        let text = if fragment.text.is_empty() {
            "[line break]"
        } else {
            &fragment.text
        };

        println!(
            "{:>4} | x={:>8.2} y={:>8.2} width={:>8.2} height={:>8.2} | {:?}",
            index + 1,
            fragment.rect.x,
            fragment.rect.y,
            fragment.rect.width,
            fragment.rect.height,
            text
        );
    }

    println!("\nFont-aware layout completed.");
    Ok(())
}

fn print_help() {
    println!(
        "\
Katz Browser - real font layout example

Usage:
  cargo run -p katz-browser --example font_layout -- <URL> <FONT_PATH> [VIEWPORT_WIDTH]

Arguments:
  URL             HTTP or HTTPS address to navigate to
  FONT_PATH       Path to a TrueType/OpenType font file
  VIEWPORT_WIDTH  Optional viewport width in CSS pixels (default: 1024)

Example:
  cargo run -p katz-browser --example font_layout -- \
https://example.com \
/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf \
1024
"
    );
}
