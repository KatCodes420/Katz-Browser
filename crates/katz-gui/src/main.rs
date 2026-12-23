use std::{error::Error, io, path::PathBuf};

mod renderer_runtime;
mod renderer_smoke;

fn main() -> Result<(), Box<dyn Error>> {
    if std::env::args().nth(1).as_deref() == Some("--renderer-document-process") {
        return renderer_runtime::renderer_document_process_main();
    }

    if std::env::args().nth(1).as_deref() == Some("--renderer-process") {
        return renderer_runtime::renderer_process_main();
    }

    if std::env::args().nth(1).as_deref() == Some("--renderer-document-smoke-test") {
        renderer_smoke::renderer_document_smoke_test()?;
        return Ok(());
    }

    if std::env::args().nth(1).as_deref() == Some("--renderer-host-smoke-test") {
        renderer_smoke::renderer_host_smoke_test()?;
        return Ok(());
    }

    if std::env::args().nth(1).as_deref() == Some("--renderer-bootstrap-smoke-test") {
        renderer_smoke::renderer_bootstrap_smoke_test()?;
        println!("Renderer process bootstrap and shutdown succeeded.");
        return Ok(());
    }

    if std::env::args().nth(1).as_deref() == Some("--renderer-resource-smoke-test") {
        renderer_smoke::renderer_resource_smoke_test()?;
        return Ok(());
    }

    if std::env::args().nth(1).as_deref() == Some("--renderer-html-video-smoke-test") {
        renderer_smoke::renderer_html_video_smoke_test()?;
        return Ok(());
    }

    if std::env::args().nth(1).as_deref() == Some("--renderer-compatibility-smoke-test") {
        renderer_smoke::renderer_compatibility_smoke_test()?;
        return Ok(());
    }

    let mut args = std::env::args().skip(1);
    let mut address: Option<String> = None;
    let mut video_path: Option<PathBuf> = None;
    let mut video_url: Option<String> = None;
    let mut isolated_renderer = false;

    while let Some(argument) = args.next() {
        if argument == "--isolated-renderer" {
            if isolated_renderer {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "--isolated-renderer may only be specified once",
                )
                .into());
            }
            isolated_renderer = true;
        } else if argument == "--video" {
            if video_path.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "--video may only be specified once",
                )
                .into());
            }

            let path = args.next().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "--video requires a file path")
            })?;

            video_path = Some(PathBuf::from(path));
        } else if argument == "--video-url" {
            if video_url.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "--video-url may only be specified once",
                )
                .into());
            }

            let url = args.next().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "--video-url requires a URL")
            })?;

            video_url = Some(url);
        } else if argument.starts_with('-') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Unknown option: {argument}"),
            )
            .into());
        } else if address.replace(argument).is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Only one page URL may be supplied",
            )
            .into());
        }
    }

    if video_path.is_some() && video_url.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Choose either --video or --video-url, not both",
        )
        .into());
    }

    if isolated_renderer && video_url.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Remote media playback is not yet available with --isolated-renderer",
        )
        .into());
    }

    // A macOS .app launched from Finder receives no URL arguments.
    let address = address.unwrap_or_else(|| "https://example.com".to_owned());

    match (video_path, video_url) {
        (Some(path), None) if isolated_renderer => {
            katz_gui::run_desktop_isolated_with_video(&address, &path)
        }
        (Some(path), None) => katz_gui::run_desktop_with_video(&address, &path),
        (None, Some(url)) => katz_gui::run_desktop_with_video_url(&address, &url),
        (None, None) if isolated_renderer => katz_gui::run_desktop_isolated(&address),
        (None, None) => katz_gui::run_desktop(&address),
        (Some(_), Some(_)) => unreachable!("mutually exclusive options were validated"),
    }
}
