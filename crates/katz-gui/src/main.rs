use std::{error::Error, io};

fn main() -> Result<(), Box<dyn Error>> {
    let address = std::env::args().nth(1).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "Usage: cargo run -p katz-gui -- https://example.com",
        )
    })?;

    katz_gui::run_desktop(&address)
}
