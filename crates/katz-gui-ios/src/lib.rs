#![cfg(target_os = "ios")]
#![deny(unsafe_op_in_unsafe_fn)]

// Temporary smoke-test destination until the browser has its own start page
// and address bar.
const DEFAULT_START_URL: &str = "https://example.com";

// Xcode calls this exported C-ABI entry point after UIKit initialization.
// The symbol attribute does not introduce unsafe memory operations.
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "C" fn start_winit_app() {
    if let Err(error) = katz_gui::run_ios(DEFAULT_START_URL) {
        eprintln!("Katz Browser iOS startup failed: {error}");
    }
}
