use std::{
    fs,
    fs::File,
    io::{Read, Write},
};

fn respond(output: &mut impl Write, value: &[u8; 4]) {
    if output.write_all(value).is_err() || output.flush().is_err() {
        std::process::exit(5);
    }
}

fn main() {
    if std::env::args().nth(1).as_deref() != Some("--renderer-process") {
        std::process::exit(2);
    }

    let stdin = std::io::stdin();
    let mut input = stdin.lock();

    let stdout = std::io::stdout();
    let mut output = stdout.lock();

    let mut command = [0u8; 4];

    if input.read_exact(&mut command).is_err() {
        std::process::exit(3);
    }

    match &command {
        b"PING" => respond(&mut output, b"PONG"),

        b"READ" => {
            let mut length_bytes = [0u8; 4];

            if input.read_exact(&mut length_bytes).is_err() {
                std::process::exit(6);
            }

            let length = u32::from_le_bytes(length_bytes) as usize;

            if length == 0 || length > 4096 {
                std::process::exit(7);
            }

            let mut path_bytes = vec![0u8; length];

            if input.read_exact(&mut path_bytes).is_err() {
                std::process::exit(8);
            }

            let path = match String::from_utf8(path_bytes) {
                Ok(value) => value,
                Err(_) => std::process::exit(9),
            };

            match File::open(path) {
                Ok(_) => respond(&mut output, b"OPEN"),
                Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                    respond(&mut output, b"DENY");
                }
                Err(_) => respond(&mut output, b"ERRO"),
            }
        }

        b"TEMP" => {
            let temp = match std::env::var_os("TEMP") {
                Some(value) => value,
                None => {
                    respond(&mut output, b"TNO!");
                    return;
                }
            };

            let path = std::path::PathBuf::from(temp).join(format!(
                "katz-renderer-temp-probe-{}.tmp",
                std::process::id()
            ));

            match fs::write(&path, b"renderer-temp-test") {
                Ok(()) => {
                    let _ = fs::remove_file(path);
                    respond(&mut output, b"TYES");
                }
                Err(error) => {
                    let code = error.raw_os_error().unwrap_or(0) as u16;
                    let hex = b"0123456789ABCDEF";

                    let response = [
                        b'E',
                        hex[((code >> 8) & 0x0f) as usize],
                        hex[((code >> 4) & 0x0f) as usize],
                        hex[(code & 0x0f) as usize],
                    ];

                    respond(&mut output, &response);
                }
            }
        }

        b"CHLD" => {
            // Use a Windows system executable rather than the probe binary
            // under the workspace, which the AppContainer cannot read.
            let system_root = match std::env::var_os("SystemRoot") {
                Some(path) => path,
                None => {
                    respond(&mut output, b"ERRO");
                    return;
                }
            };
            let executable = std::path::PathBuf::from(system_root)
                .join("System32")
                .join("cmd.exe");

            match std::process::Command::new(executable)
                .args(["/d", "/c", "exit", "0"])
                .spawn()
            {
                Ok(mut child) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    respond(&mut output, b"SPAW");
                }
                Err(error) if error.raw_os_error() == Some(367) => {
                    respond(&mut output, b"DENY");
                }
                Err(error) => {
                    let code = error.raw_os_error().unwrap_or(0) as u32;
                    let hex = b"0123456789ABCDEF";
                    let response = [
                        b'E',
                        hex[((code >> 8) & 0x0f) as usize],
                        hex[((code >> 4) & 0x0f) as usize],
                        hex[(code & 0x0f) as usize],
                    ];
                    respond(&mut output, &response);
                }
            }
        }
        b"HANG" => {
            respond(&mut output, b"LIVE");

            loop {
                std::thread::sleep(std::time::Duration::from_secs(60));
            }
        }

        _ => std::process::exit(4),
    }
}
