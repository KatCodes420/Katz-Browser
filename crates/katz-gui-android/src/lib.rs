#![cfg(target_os = "android")]
#![deny(unsafe_op_in_unsafe_fn)]

// This wrapper uses Android's built-in NativeActivity for the first native
// bring-up. Winit supplies the matching android-activity API.
use jni::{JavaVM, objects::JObject};
use winit::platform::android::activity::AndroidApp;

// Temporary smoke-test destination until the browser has its own start page
// and address bar.
const DEFAULT_START_URL: &str = "https://example.com";

// Initialize the system certificate verifier before any HTTP client can run.
// AndroidApp keeps both JNI handles valid while this initialization executes.
#[allow(unsafe_code)]
fn initialize_android_tls(app: &AndroidApp) -> jni::errors::Result<()> {
    let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr().cast()) };

    vm.attach_current_thread(|env| {
        // AndroidApp owns this global reference; borrow it without taking ownership.
        let raw_activity = app.activity_as_ptr() as jni::sys::jobject;
        let activity = unsafe { env.as_cast_raw::<JObject>(&raw_activity)? };
        let context = env.new_local_ref(&*activity)?;
        rustls_platform_verifier::android::init_with_env(env, context)
    })
}

// The exported symbol is required by android-activity.
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub fn android_main(app: AndroidApp) {
    if let Err(error) = initialize_android_tls(&app) {
        eprintln!("Katz Browser Android TLS initialization failed: {error:?}");
        return;
    }

    if let Err(error) = katz_gui::run_android(app, DEFAULT_START_URL) {
        eprintln!("Katz Browser Android startup failed: {error}");
    }
}
