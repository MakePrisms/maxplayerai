//! Test helpers shared with the `maxplayer` crate's tests. Not part of the library's API.

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};

/// A relay front for tests: `nostr-relay-builder`'s `LocalRelay` serves no NIP-11 document, so
/// this listens on another loopback port, answers a plain HTTP request with a NIP-11 document whose
/// `self` is `relay_self`, and passes a WebSocket upgrade through to `upstream`
/// (`ws://127.0.0.1:<port>`) byte for byte. Returns the front's `ws://` URL. The listener thread
/// lives until the test process exits.
pub fn nip11_front(upstream: &str, relay_self: &str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let up = upstream
        .trim_start_matches("ws://")
        .trim_end_matches('/')
        .to_owned();
    let doc = format!(r#"{{"name":"test relay","pubkey":null,"self":"{relay_self}"}}"#);
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut conn) = conn else { continue };
            let (up, doc) = (up.clone(), doc.clone());
            std::thread::spawn(move || {
                // The request head, to its blank line (16 KiB at most).
                let mut head = vec![0u8; 16 * 1024];
                let mut n = 0;
                while n < head.len() && !head[..n].windows(4).any(|w| w == b"\r\n\r\n") {
                    match conn.read(&mut head[n..]) {
                        Ok(0) | Err(_) => break,
                        Ok(k) => n += k,
                    }
                }
                let text = String::from_utf8_lossy(&head[..n]).to_ascii_lowercase();
                if !text.contains("upgrade: websocket") {
                    let _ = write!(
                        conn,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/nostr+json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        doc.len(),
                        doc
                    );
                    return;
                }
                let Ok(mut upstream) = TcpStream::connect(&up) else {
                    return;
                };
                if upstream.write_all(&head[..n]).is_err() {
                    return;
                }
                let (Ok(mut back), Ok(mut down)) = (conn.try_clone(), upstream.try_clone()) else {
                    return;
                };
                std::thread::spawn(move || {
                    let _ = std::io::copy(&mut down, &mut back);
                    let _ = back.shutdown(Shutdown::Both);
                });
                let _ = std::io::copy(&mut conn, &mut upstream);
                let _ = upstream.shutdown(Shutdown::Both);
            });
        }
    });
    format!("ws://{addr}")
}
