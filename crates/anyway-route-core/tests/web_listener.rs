// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The face served with a web listener (`control::serve_on`) on 127.0.0.1: the page's files over
//! HTTP, and the face over AES70 on a WebSocket, as the routing page reaches it, beside OCP.1
//! over TCP. A bare core, no engine, no sound device, no multicast.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyway_control_client::{generic, Caller, Limits};
use anyway_control_net::controller::{connect_tcp, connect_ws};
use anyway_control_net::device::ListenerKind;
use anyway_control_net::web::{File, WebOptions};
use anyway_route_core::control::{self, extension, Clock, Listen};
use anyway_route_core::core::{Core, NewPatch};
use anyway_route_core::send_state::SendRules;
use anyway_route_core::store::Store;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const PATIENCE: Duration = Duration::from_secs(20);

static FILES: &[File] = &[File::new(
    "/index.html",
    "text/html; charset=utf-8",
    b"<!doctype html><title>Routing</title>",
)];

struct Folder(std::path::PathBuf);

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn folder(tag: &str) -> Folder {
    let d = std::env::temp_dir().join(format!(
        "anyway-route-web-listener-{}-{tag}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Folder(d)
}

async fn soon<T>(what: &str, fut: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(PATIENCE, fut)
        .await
        .unwrap_or_else(|_| panic!("{what}: no outcome in time"))
}

/// One HTTP/1.1 GET of `path` with `Host` set to the listener's address: the whole answer.
async fn get(addr: SocketAddr, path: &str) -> String {
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    let head = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    s.write_all(head.as_bytes()).await.unwrap();
    let mut answer = Vec::new();
    s.read_to_end(&mut answer).await.unwrap();
    String::from_utf8_lossy(&answer).into_owned()
}

#[test]
fn the_web_listener_serves_the_page_and_the_face_over_websocket() {
    let dir = folder("serve");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let core = Arc::new(Mutex::new(Core::open_with(
            Store::at(dir.0.join("patch.toml")),
            None,
            NewPatch {
                name: "Web listener test".into(),
                device: None,
                outputs: vec!["Out 1".into(), "Out 2".into()],
                input_device: None,
                inputs: Vec::new(),
                send_name: String::new(),
            },
            SendRules::default(),
            true,
            0,
            1_000,
        )));
        let clock: Clock = Arc::new(|| (0, 1_000));
        let face = control::build(core.clone(), clock);
        let extension_ono = face.extension.ono();
        let loopback = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        let served = control::serve_on(
            face,
            core.clone(),
            Listen {
                tcp: loopback,
                web: Some((loopback, WebOptions::new(FILES))),
            },
        )
        .await
        .expect("both listeners bind on loopback");
        let bound = served.server.bound().to_vec();
        assert_eq!(bound.len(), 2);
        assert_eq!(bound[0].kind, ListenerKind::Tcp);
        assert_eq!(bound[1].kind, ListenerKind::WebSocket);
        let (tcp, web) = (bound[0].addr, bound[1].addr);
        tokio::spawn(served.server.run());

        // The page's file, at / and by its name.
        for path in ["/", "/index.html"] {
            let answer = soon("get", get(web, path)).await;
            assert!(answer.starts_with("HTTP/1.1 200"), "{path}: {answer}");
            assert!(answer.ends_with("<title>Routing</title>"), "{answer}");
        }
        assert!(soon("get", get(web, "/nothing.js"))
            .await
            .starts_with("HTTP/1.1 404"));

        // The face over WebSocket, as a page reaches it, and over TCP: one device.
        let ws = soon("ws", connect_ws(&format!("ws://{web}/"), Limits::default()))
            .await
            .expect("the WebSocket opens");
        assert_eq!(
            soon("role", ws.call(generic::role_of(extension_ono)))
                .await
                .unwrap(),
            extension::ROLE
        );
        let over_tcp = soon("tcp", connect_tcp(tcp, Limits::default()))
            .await
            .expect("connects over TCP");
        assert_eq!(
            soon("role", over_tcp.call(generic::role_of(extension_ono)))
                .await
                .unwrap(),
            extension::ROLE
        );
        let open = served.handle.with(|d| d.sessions_open()).await;
        assert_eq!(open, Some(2), "one session each, of one device");
        ws.close();
        over_tcp.close();
    });
}
