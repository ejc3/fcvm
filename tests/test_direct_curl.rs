//! A request a test makes to a guest or a published port must not go through the host's proxy.
//!
//! On a host that exports `http_proxy`, curl sent the request there and the proxy's own error
//! page (HTTP 403, exit status 0) read as an answer from the target. The restore test that
//! asserts a held clone answers nobody then failed with "a held clone answered a client
//! outside", and a test that asserts an answer would have passed with the clone unreachable.

mod common;

use std::io::{Read, Write};

/// With a proxy that answers every request, a request to a port nothing listens on still fails
/// to connect.
#[test]
fn a_direct_curl_does_not_ask_the_proxy_of_the_environment() {
    let proxy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
    std::thread::spawn(move || {
        for client in proxy.incoming() {
            let mut client = client.unwrap();
            let _ = client.read(&mut [0u8; 4096]);
            let _ = client.write_all(
                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 6\r\nConnection: close\r\n\r\nrefuse",
            );
        }
    });
    // Bound and never listening: a connect is refused, and no other process can take the port.
    use nix::sys::socket::{
        bind, getsockname, socket, AddressFamily, SockFlag, SockType, SockaddrIn,
    };
    use std::os::fd::AsRawFd;
    let silent = socket(
        AddressFamily::Inet,
        SockType::Stream,
        SockFlag::SOCK_CLOEXEC,
        None,
    )
    .unwrap();
    bind(silent.as_raw_fd(), &SockaddrIn::new(127, 0, 0, 1, 0)).unwrap();
    let port = getsockname::<SockaddrIn>(silent.as_raw_fd())
        .unwrap()
        .port();

    let output = common::direct_curl()
        .env("http_proxy", &proxy_url)
        .env_remove("no_proxy")
        .env_remove("NO_PROXY")
        .args(["-sS", "--max-time", "5"])
        .arg(format!("http://127.0.0.1:{port}/"))
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(7),
        "a request to a port nothing listens on must fail to connect, but curl printed {:?} {:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Every curl the tests start on the host comes from [`common::direct_curl`].
#[test]
fn host_curls_are_made_by_the_direct_helper() {
    let tests = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let call = concat!("Command::new(", "\"curl\")");
    let mut found = Vec::new();
    for dir in [tests.clone(), tests.join("common")] {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|ext| ext == "rs") {
                let source = std::fs::read_to_string(&path).unwrap();
                let file = path.strip_prefix(&tests).unwrap();
                for (line, text) in source.lines().enumerate() {
                    if text.contains(call) {
                        found.push((file.to_owned(), line + 1));
                    }
                }
            }
        }
    }
    assert!(
        found.len() == 1 && found[0].0 == std::path::Path::new("common/mod.rs"),
        "only common::direct_curl may start curl on the host, found {found:?}"
    );
}
