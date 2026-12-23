#![cfg(any(target_os = "linux", target_os = "windows"))]

use std::{
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const SMOKE_TEST_TIMEOUT: Duration = Duration::from_secs(60);

#[test]
fn isolated_html_video_pipeline_runs_through_renderer_ipc() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_katz-gui"))
        .arg("--renderer-html-video-smoke-test")
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("failed to launch the HTML video renderer smoke test");

    let deadline = Instant::now() + SMOKE_TEST_TIMEOUT;

    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                assert!(
                    status.success(),
                    "isolated HTML video renderer smoke test failed: {status}"
                );
                break;
            }
            Ok(None) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(50));
            }
            Ok(None) => {
                let kill_result = child.kill();
                let wait_result = child.wait();

                panic!(
                    "isolated HTML video renderer smoke test exceeded \
                     {SMOKE_TEST_TIMEOUT:?}; kill={kill_result:?}, \
                     wait={wait_result:?}"
                );
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();

                panic!("could not monitor HTML video smoke-test process: {error}");
            }
        }
    }
}
