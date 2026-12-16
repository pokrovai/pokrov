use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::{Arc, Mutex},
    time::Duration,
};

use super::TRACE_MODEL;

pub(super) struct RawResponse {
    pub(super) status: u16,
    pub(super) content_type: &'static str,
    pub(super) body: String,
}

pub(super) struct RawProvider {
    pub(super) base_url: String,
    requests: Arc<Mutex<Vec<String>>>,
    handle: std::thread::JoinHandle<()>,
}

impl RawProvider {
    pub(super) fn captured_requests(&self) -> Vec<String> {
        self.requests.lock().expect("request lock").clone()
    }

    pub(super) fn join(self) {
        self.handle.join().expect("provider thread should exit");
    }
}

fn read_http_request(socket: &mut TcpStream) -> String {
    let _ = socket.set_read_timeout(Some(Duration::from_secs(5)));
    let mut request = Vec::new();
    let mut buffer = [0u8; 2048];
    let header_end = loop {
        if let Some(position) = request.windows(4).position(|window| window == b"\r\n\r\n") {
            break position + 4;
        }
        match socket.read(&mut buffer) {
            Ok(0) | Err(_) => return String::from_utf8_lossy(&request).into_owned(),
            Ok(read) => request.extend_from_slice(&buffer[..read]),
        }
    };

    let headers = String::from_utf8_lossy(&request[..header_end]).into_owned();
    let content_length = headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    while request.len() < header_end + content_length {
        match socket.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(read) => request.extend_from_slice(&buffer[..read]),
        }
    }

    String::from_utf8_lossy(&request).into_owned()
}

pub(super) fn start_raw_provider(responses: Vec<RawResponse>) -> RawProvider {
    let listener = TcpListener::bind("127.0.0.1:0").expect("provider listener should bind");
    let address = listener.local_addr().expect("provider address");
    let requests = Arc::new(Mutex::new(Vec::new()));
    let captured = requests.clone();
    let handle = std::thread::spawn(move || {
        for response in responses {
            let Ok((mut socket, _)) = listener.accept() else {
                return;
            };
            let request = read_http_request(&mut socket);
            captured.lock().expect("request lock").push(request);
            let reason = match response.status {
                200 => "OK",
                503 => "Service Unavailable",
                _ => "Error",
            };
            let rendered = format!(
                "HTTP/1.1 {} {reason}\r\ncontent-type: {}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                response.status,
                response.content_type,
                response.body.len(),
                response.body,
            );
            let _ = socket.write_all(rendered.as_bytes());
            let _ = socket.flush();
        }
    });
    RawProvider { base_url: format!("http://{address}/v1"), requests, handle }
}

pub(super) fn json_success_body() -> String {
    serde_json::json!({
        "id": "chatcmpl-trace",
        "object": "chat.completion",
        "created": 1,
        "model": TRACE_MODEL,
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": "ok"},
            "finish_reason": "stop"
        }]
    })
    .to_string()
}

pub(super) fn sse_success_body() -> String {
    "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n"
        .to_string()
}
