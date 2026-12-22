// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Scripted stand-in for the octog service, used by the D-tests of RFC 0269 §12.
//!
//! `fake-child <scenario> [<arg>] [--bind host:port] [--pidfile path] [--marker path]
//! [--delay-ms n] [--touch path]`
//!
//! | scenario | behaviour |
//! | --- | --- |
//! | `healthy <commit>` | `200` identity JSON with `OCTOG_BOOT_ID` from the environment |
//! | `foreign <commit>` | `200` identity JSON with a fixed foreign boot identity |
//! | `after-marker <commit>` | `foreign` until `--marker` exists, then `healthy` |
//! | `redirect` | `302` to another address |
//! | `garbage` | `200` with the plain text `ok` |
//! | `hang` | never listens, never exits |
//! | `exit <code>` | exits at once |
//! | `rebuild` | writes the names of its environment variables and `OCTOG_COMMIT` to `--marker`, exits `0` |
//! | `rebuild-fail` | like `rebuild`, exits `1` |

use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::Duration;

const FOREIGN_BOOT_ID: &str = "0123456789abcdef0123456789abcdef";

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    if arguments.first().map(String::as_str) != Some("fake-child") || arguments.len() < 2 {
        eprintln!("usage: fake-child <scenario> [<arg>] [options]");
        std::process::exit(2);
    }
    let scenario = arguments[1].clone();
    let mut argument = None;
    let mut bind = None;
    let mut pidfile = None;
    let mut marker = None;
    let mut delay = 0;
    let mut touch = None;
    let mut index = 2;
    while index < arguments.len() {
        match arguments[index].as_str() {
            "--bind" => bind = Some(arguments.get(index + 1).cloned()),
            "--pidfile" => pidfile = arguments.get(index + 1).cloned(),
            "--marker" => marker = arguments.get(index + 1).cloned(),
            "--delay-ms" => {
                delay = arguments
                    .get(index + 1)
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0)
            }
            "--touch" => touch = arguments.get(index + 1).cloned(),
            other => {
                argument = Some(other.to_owned());
                index += 1;
                continue;
            }
        }
        index += 2;
    }
    if let Some(path) = pidfile {
        let _ = std::fs::write(path, std::process::id().to_string());
    }
    if let Some(path) = touch
        && let Ok(mut file) = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(&path)
        && let Ok(()) = file.write_all(b"written by the child\n")
    {
        let _ = file.flush();
    }
    match scenario.as_str() {
        "exit" => std::process::exit(
            argument
                .as_deref()
                .and_then(|c| c.parse().ok())
                .unwrap_or(1),
        ),
        "rebuild" | "rebuild-fail" => {
            if let Some(path) = marker {
                let mut lines: Vec<String> = std::env::vars_os()
                    .map(|(name, _)| name.to_string_lossy().into_owned())
                    .collect();
                lines.sort();
                lines.push(format!(
                    "OCTOG_COMMIT={}",
                    std::env::var("OCTOG_COMMIT").unwrap_or_default()
                ));
                let _ = std::fs::write(path, lines.join("\n") + "\n");
            }
            std::process::exit(if scenario == "rebuild" { 0 } else { 1 });
        }
        // A descendant that ignores `TERM` in the same process group; its pid goes to the
        // scenario argument. The leader itself dies on `TERM`, the descendant does not.
        "tree" => {
            if let Some(path) = argument.as_deref() {
                let _ = std::process::Command::new("/bin/sh")
                    // The pid-file path is a positional argument, never interpolated into the
                    // script: a temp dir containing an apostrophe would break the quoting.
                    .args([
                        "-c",
                        "trap '' TERM; echo $$ > \"$1\"; while :; do sleep 1; done",
                        "fake-child-tree",
                        path,
                    ])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn();
            }
        }
        // Foreign until the marker exists, then silent (the port stays closed).
        "foreign-then-hang"
            if marker
                .as_deref()
                .is_some_and(|path| std::path::Path::new(path).exists()) =>
        {
            loop {
                std::thread::park();
            }
        }
        _ => {}
    }
    if scenario == "hang" {
        loop {
            std::thread::park();
        }
    }
    let Some(bind) = bind.flatten() else {
        std::process::exit(2);
    };
    if delay > 0 {
        std::thread::sleep(Duration::from_millis(delay));
    }
    // A taken port is exactly what octog reports with exit code 4.
    let Ok(listener) = TcpListener::bind(&bind) else {
        eprintln!("fake-child: cannot bind");
        std::process::exit(4);
    };
    let boot_id = std::env::var("OCTOG_BOOT_ID").unwrap_or_else(|_| "none".to_owned());
    let commit = argument.unwrap_or_default();
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
        let mut request = [0u8; 4096];
        let _ = stream.read(&mut request);
        let healthy_now = match scenario.as_str() {
            "healthy" => true,
            "foreign" => false,
            "after-marker" => marker
                .as_deref()
                .is_some_and(|path| std::path::Path::new(path).exists()),
            _ => false,
        };
        let response = match scenario.as_str() {
            "redirect" => "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/healthz\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_owned(),
            "garbage" => text_response(200, "ok"),
            _ if healthy_now => text_response(
                200,
                &format!(
                    "{{\"status\":\"ok\",\"version\":\"fake\",\"commit\":\"{commit}\",\"boot_id\":\"{boot_id}\"}}"
                ),
            ),
            _ => text_response(
                200,
                &format!(
                    "{{\"status\":\"ok\",\"version\":\"fake\",\"commit\":\"{commit}\",\"boot_id\":\"{FOREIGN_BOOT_ID}\"}}"
                ),
            ),
        };
        let _ = stream.write_all(response.as_bytes());
        let _ = stream.flush();
    }
}

fn text_response(status: u16, body: &str) -> String {
    format!(
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}
