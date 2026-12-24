#![cfg(windows)]

use std::{
    fs::{self, OpenOptions},
    io::{Read, Write},
    path::Path,
    process,
    time::{SystemTime, UNIX_EPOCH},
};

use katz_sandbox::spawn_renderer;

fn start_probe() -> katz_sandbox::SandboxedRenderer {
    let executable = Path::new(env!("CARGO_BIN_EXE_renderer-probe"));

    spawn_renderer(executable).expect("renderer should launch in an AppContainer")
}

fn read_response(renderer: &mut katz_sandbox::SandboxedRenderer) -> [u8; 4] {
    let mut response = [0u8; 4];

    renderer
        .stdout()
        .read_exact(&mut response)
        .expect("renderer should return a response");

    response
}

#[test]
fn appcontainer_renderer_exchanges_ipc_messages() {
    let mut renderer = start_probe();

    renderer.stdin().write_all(b"PING").unwrap();
    renderer.stdin().flush().unwrap();

    assert_eq!(read_response(&mut renderer), *b"PONG");
}

#[test]
fn appcontainer_renderer_cannot_create_child_processes() {
    let mut renderer = start_probe();

    renderer.stdin().write_all(b"CHLD").unwrap();
    renderer.stdin().flush().unwrap();

    let response = read_response(&mut renderer);
    assert_eq!(
        response,
        *b"DENY",
        "Expected ERROR_CHILD_PROCESS_BLOCKED; probe returned {:?} ({})",
        response,
        String::from_utf8_lossy(&response)
    );
}

#[test]
fn appcontainer_renderer_can_write_to_private_temp() {
    let mut renderer = start_probe();

    renderer.stdin().write_all(b"TEMP").unwrap();
    renderer.stdin().flush().unwrap();

    let response = read_response(&mut renderer);

    assert_eq!(
        response,
        *b"TYES",
        "renderer TEMP response: {}",
        String::from_utf8_lossy(&response)
    );
}

#[test]
fn appcontainer_renderer_cannot_read_host_temp_file() {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock should be valid")
        .as_nanos();

    let host_file =
        std::env::temp_dir().join(format!("katz-host-private-{}-{unique}.tmp", process::id()));

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&host_file)
        .expect("host test file should be created");

    file.write_all(b"host-private-test-data").unwrap();
    drop(file);

    let result = {
        let path = host_file
            .to_str()
            .expect("test path should be valid UTF-8")
            .as_bytes();

        assert!(path.len() <= 4096);

        let mut renderer = start_probe();

        renderer.stdin().write_all(b"READ").unwrap();
        renderer
            .stdin()
            .write_all(&(path.len() as u32).to_le_bytes())
            .unwrap();
        renderer.stdin().write_all(path).unwrap();
        renderer.stdin().flush().unwrap();

        read_response(&mut renderer)
    };

    let cleanup = fs::remove_file(&host_file);

    assert!(cleanup.is_ok(), "host test file should be removed");

    assert_eq!(
        result, *b"DENY",
        "AppContainer renderer must not read the browser user's host temp file"
    );
}

#[test]
fn closing_job_terminates_renderer() {
    let mut renderer = start_probe();

    renderer.stdin().write_all(b"HANG").unwrap();
    renderer.stdin().flush().unwrap();

    assert_eq!(
        read_response(&mut renderer),
        *b"LIVE",
        "renderer should acknowledge that it is running"
    );

    renderer
        .shutdown(std::time::Duration::from_secs(5))
        .expect("closing the Job Object should terminate the renderer");
}
