//! A console for tests: answers each request with the next scripted reply
//! and records what it was sent.

use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{Arc, Mutex},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub(crate) struct Reply {
    status: u16,
    headers: String,
    body: String,
}

impl Reply {
    pub(crate) fn json(status: u16, body: &str) -> Self {
        Self { status, headers: "content-type: application/json\r\n".into(), body: body.into() }
    }

    pub(crate) fn error(status: u16, code: &str) -> Self {
        Self::json(status, &format!(r#"{{"error":{{"code":"{code}","message":"No."}}}}"#))
    }

    pub(crate) fn redirect(to: &str) -> Self {
        Self { status: 307, headers: format!("location: {to}\r\n"), body: String::new() }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Request {
    pub(crate) path: String,
    pub(crate) token: Option<String>,
    pub(crate) body: serde_json::Value,
}

pub(crate) struct MockConsole {
    pub(crate) url: String,
    seen: Arc<Mutex<Vec<Request>>>,
}

impl MockConsole {
    pub(crate) async fn start(replies: Vec<Reply>) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let mut replies: VecDeque<Reply> = replies.into();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut raw = Vec::new();
                let mut buffer = [0u8; 4096];
                let (head, length) = loop {
                    let read = socket.read(&mut buffer).await.unwrap_or(0);
                    if read == 0 { break (raw.len(), 0); }
                    raw.extend_from_slice(&buffer[..read]);
                    let Some(end) = raw.windows(4).position(|window| window == b"\r\n\r\n") else { continue };
                    let headers = String::from_utf8_lossy(&raw[..end]).to_ascii_lowercase();
                    let length = headers.lines().find_map(|line| line.strip_prefix("content-length: ")).map_or(0, |value| value.trim().parse().unwrap());
                    break (end + 4, length);
                };
                while raw.len() < head + length {
                    let read = socket.read(&mut buffer).await.unwrap_or(0);
                    if read == 0 { break; }
                    raw.extend_from_slice(&buffer[..read]);
                }
                let headers = String::from_utf8_lossy(&raw[..head]).into_owned();
                log.lock().unwrap().push(Request {
                    path: headers.split_whitespace().nth(1).unwrap_or_default().to_owned(),
                    token: headers.lines().find_map(|line| line.split_once(": ").filter(|(name, _)| name.eq_ignore_ascii_case("authorization"))).map(|(_, value)| value.trim_start_matches("Bearer ").to_owned()),
                    body: serde_json::from_slice(&raw[head..]).unwrap_or_default(),
                });
                let reply = replies.pop_front().unwrap_or_else(|| Reply::error(503, "no_more_replies"));
                let response = format!("HTTP/1.1 {} X\r\n{}content-length: {}\r\nconnection: close\r\n\r\n{}", reply.status, reply.headers, reply.body.len(), reply.body);
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        Self { url, seen }
    }

    pub(crate) fn requests(&self) -> Vec<Request> {
        self.seen.lock().unwrap().clone()
    }
}

pub(crate) fn temp_dir(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("opendesk-company-{name}-{}-{:08x}", std::process::id(), rand::random::<u32>()));
    std::fs::create_dir_all(&path).unwrap();
    path
}

/// A sync answer with one relay, one allowed viewer and one other device.
/// `edit` changes it before it is used.
pub(crate) fn sync_reply(edit: impl FnOnce(&mut serde_json::Value)) -> String {
    let mut reply = serde_json::json!({
        "org_name": "Acme", "device_name": "Front desk", "group": "Shops", "plan_active": true,
        "policy": {
            "viewers": "anyone", "skip_prompt": false, "allow_control": null, "allow_files": null, "allow_clipboard": null,
            "allow_audio": null, "allow_forwarding": null, "record_sessions": null, "idle_timeout_minutes": null,
            "allowed_hours": null, "prevent_leave": false,
        },
        "relays": [{"id": "r1", "url": RELAY, "region": "Frankfurt", "pass": PASS}],
        "allowed_viewers": [{"peer_id": VIEWER, "label": "Sam (Laptop)"}],
        "directory": [{"peer_id": "222222222", "name": "Office", "group": "Shops", "os": "linux", "online": true}],
        "sync_seconds": 60,
    });
    edit(&mut reply);
    reply.to_string()
}

pub(crate) const RELAY: &str = "wss://eu.example.com/ws";
pub(crate) const PASS: &str = "odp1.payload.signature";
pub(crate) const VIEWER: &str = "123456789";
/// This device's ID in the tests.
pub(crate) const SELF: &str = "111111111";
