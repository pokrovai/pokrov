//! Raw TCP scripted provider fixture for native Codex handler tests.
//!
//! Every test controls upstream responses, captures the exact request bytes
//! and uses synthetic credentials without reaching a real provider.

use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{Arc, Mutex},
    time::Duration,
};

use serde_json::Value;

#[derive(Clone)]
pub(crate) struct CapturedRequest {
    pub(crate) method: String,
    pub(crate) path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl CapturedRequest {
    pub(crate) fn values(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(header, _)| header == name)
            .map(|(_, value)| value.as_str())
            .collect()
    }

    pub(crate) fn json_body(&self) -> Value {
        serde_json::from_slice(&self.body).expect("captured body should be JSON")
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ResponseScript {
    pub(crate) status: u16,
    pub(crate) reason: &'static str,
    pub(crate) headers: Vec<(&'static str, String)>,
    pub(crate) body: String,
}

impl ResponseScript {
    pub(crate) fn json(body: impl Into<String>) -> Self {
        Self {
            status: 200,
            reason: "OK",
            headers: vec![("content-type", "application/json".to_string())],
            body: body.into(),
        }
    }

    pub(crate) fn status(status: u16, reason: &'static str, body: impl Into<String>) -> Self {
        Self {
            status,
            reason,
            headers: vec![("content-type", "application/json".to_string())],
            body: body.into(),
        }
    }

    pub(crate) fn event_stream(body: impl Into<String>) -> Self {
        Self {
            status: 200,
            reason: "OK",
            headers: vec![("content-type", "text/event-stream; charset=utf-8".to_string())],
            body: body.into(),
        }
    }

    pub(crate) fn with_header(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.headers.push((name, value.into()));
        self
    }

    fn encode(&self) -> Vec<u8> {
        let mut head = format!(
            "HTTP/1.1 {} {}\r\ncontent-length: {}\r\nconnection: close\r\n",
            self.status,
            self.reason,
            self.body.len()
        );
        for (name, value) in &self.headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str("\r\n");
        let mut bytes = head.into_bytes();
        bytes.extend_from_slice(self.body.as_bytes());
        bytes
    }
}

pub(crate) struct ScriptedProvider {
    pub(crate) base_url: String,
    requests: Arc<Mutex<Vec<CapturedRequest>>>,
}

impl ScriptedProvider {
    pub(crate) fn requests(&self) -> Vec<CapturedRequest> {
        self.requests.lock().expect("request capture lock").clone()
    }

    pub(crate) fn request_count(&self) -> usize {
        self.requests.lock().expect("request capture lock").len()
    }
}

pub(crate) fn spawn_scripted_provider(scripts: Vec<ResponseScript>) -> ScriptedProvider {
    let listener = TcpListener::bind("127.0.0.1:0").expect("provider listener should bind");
    let addr = listener.local_addr().expect("provider listener should expose local addr");
    let requests = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&requests);

    std::thread::spawn(move || {
        for script in scripts {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let Some(request) = read_http_request(&mut stream) else {
                return;
            };
            captured.lock().expect("request capture lock").push(request);
            let _ = stream.write_all(&script.encode());
            let _ = stream.flush();
        }
    });

    ScriptedProvider { base_url: format!("http://{addr}"), requests }
}

pub(crate) fn spawn_responding_provider<F>(responder: F) -> ScriptedProvider
where
    F: FnOnce(&CapturedRequest) -> ResponseScript + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").expect("provider listener should bind");
    let addr = listener.local_addr().expect("provider listener should expose local addr");
    let requests = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&requests);

    std::thread::spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let Some(request) = read_http_request(&mut stream) else {
            return;
        };
        let script = responder(&request);
        captured.lock().expect("request capture lock").push(request);
        let _ = stream.write_all(&script.encode());
        let _ = stream.flush();
    });

    ScriptedProvider { base_url: format!("http://{addr}"), requests }
}

fn read_http_request(stream: &mut std::net::TcpStream) -> Option<CapturedRequest> {
    let mut raw = Vec::new();
    let mut buffer = [0u8; 4096];
    while !raw.windows(4).any(|window| window == b"\r\n\r\n") {
        let read = stream.read(&mut buffer).ok()?;
        if read == 0 {
            return None;
        }
        raw.extend_from_slice(&buffer[..read]);
    }

    let header_end = raw.windows(4).position(|window| window == b"\r\n\r\n")? + 4;
    let header_text = String::from_utf8_lossy(&raw[..header_end]).to_string();
    let mut lines = header_text.split("\r\n");
    let request_line = lines.next()?.to_string();
    let mut headers = Vec::new();
    let mut content_length = 0usize;
    for line in lines.filter(|line| !line.is_empty()) {
        let (name, value) = line.split_once(':')?;
        if name.trim().eq_ignore_ascii_case("content-length") {
            content_length = value.trim().parse().unwrap_or(0);
        }
        headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
    }

    let mut body = raw[header_end..].to_vec();
    while body.len() < content_length {
        let read = stream.read(&mut buffer).ok()?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&buffer[..read]);
    }

    let mut request_parts = request_line.split(' ');
    let method = request_parts.next()?;
    let path = request_parts.next()?;
    Some(CapturedRequest { method: method.to_string(), path: path.to_string(), headers, body })
}
