use std::{error::Error, io, path::PathBuf};

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let mut address: Option<String> = None;
    let mut video_path: Option<PathBuf> = None;
    let mut video_url: Option<String> = None;

    while let Some(argument) = args.next() {
        if argument == "--video" {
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

    // A macOS .app launched from Finder receives no URL arguments.
    let address = address.unwrap_or_else(|| "https://example.com".to_owned());

    match (video_path, video_url) {
        (Some(path), None) => katz_gui::run_desktop_with_video(&address, &path),
        (None, Some(url)) => katz_gui::run_desktop_with_video_url(&address, &url),
        (None, None) => katz_gui::run_desktop(&address),
        (Some(_), Some(_)) => unreachable!("mutually exclusive options were validated"),
    }
}
