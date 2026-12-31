//! A minimal HTTP server standing in for a homeserver in tests.
//!
//! Serves canned JSON responses from a route table on `127.0.0.1` and records
//! every request, so discovery, login, and device flows can be exercised
//! without a real homeserver. Unrouted paths answer `404 M_UNRECOGNIZED`.

use std::{
    collections::HashMap,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

/// One recorded HTTP request.
#[derive(Debug, Clone)]
pub struct RecordedRequest {
    pub method: String,
    pub path: String,
    // POST bodies are asserted by the login and device tests.
    #[allow(dead_code)]
    pub body: String,
}

type Route = (u16, String);

/// A mock homeserver bound to an ephemeral port on `127.0.0.1`.
pub struct MockHomeserver {
    base_url: String,
    routes: Arc<Mutex<HashMap<String, Route>>>,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    shutdown: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl MockHomeserver {
    /// Start serving. `/_matrix/client/versions` is seeded by default; every
    /// other path 404s until [`MockHomeserver::route`] adds it.
    pub fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock homeserver");
        let port = listener.local_addr().expect("mock homeserver port").port();
        listener
            .set_nonblocking(true)
            .expect("nonblocking mock listener");

        let routes = Arc::new(Mutex::new(HashMap::new()));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let shutdown = Arc::new(AtomicBool::new(false));

        // Every real homeserver serves its supported versions, and the SDK
        // fetches them lazily on the first request when discovery did not
        // already record them.
        routes.lock().unwrap().insert(
            "/_matrix/client/versions".to_string(),
            (
                200,
                r#"{"versions":["v1.11"],"unstable_features":{}}"#.to_string(),
            ),
        );

        let (loop_routes, loop_requests, loop_shutdown) =
            (routes.clone(), requests.clone(), shutdown.clone());
        let thread = thread::spawn(move || {
            while !loop_shutdown.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let (routes, requests) = (loop_routes.clone(), loop_requests.clone());
                        thread::spawn(move || {
                            let _ = handle_connection(stream, &routes, &requests);
                        });
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            base_url: format!("http://127.0.0.1:{port}"),
            routes,
            requests,
            shutdown,
            thread: Some(thread),
        }
    }

    /// The server's origin, e.g. `http://127.0.0.1:34567`.
    pub fn base_url(&self) -> String {
        self.base_url.clone()
    }

    /// Serve `body` with `status` for requests to `path`. Replaces any earlier
    /// route for the same path.
    pub fn route(&self, path: &str, status: u16, body: &str) {
        self.routes
            .lock()
            .unwrap()
            .insert(path.to_string(), (status, body.to_string()));
    }

    /// Everything the server has seen so far, in arrival order.
    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().unwrap().clone()
    }

    /// The recorded requests whose path starts with `prefix`.
    pub fn requests_for(&self, prefix: &str) -> Vec<RecordedRequest> {
        self.requests()
            .into_iter()
            .filter(|request| request.path.starts_with(prefix))
            .collect()
    }
}

impl Drop for MockHomeserver {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn handle_connection(
    mut stream: TcpStream,
    routes: &Mutex<HashMap<String, Route>>,
    requests: &Mutex<Vec<RecordedRequest>>,
) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;

    // Buffer until the header block ends, then read the body per
    // Content-Length.
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            return Ok(()); // Client hung up before sending a full request.
        }
        buf.extend_from_slice(&chunk[..read]);
        if let Some(position) = find_subslice(&buf, b"\r\n\r\n") {
            break position + 4;
        }
    };

    let head = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = head.lines();
    let mut request_line = lines.next().unwrap_or_default().split_whitespace();
    let method = request_line.next().unwrap_or_default().to_string();
    let target = request_line.next().unwrap_or_default().to_string();
    let content_length = lines
        .filter(|line| line.to_ascii_lowercase().starts_with("content-length:"))
        .find_map(|line| {
            line.split_once(':')
                .and_then(|(_, value)| value.trim().parse::<usize>().ok())
        })
        .unwrap_or(0);

    let mut body = buf[header_end..].to_vec();
    while body.len() < content_length {
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    body.truncate(content_length.min(body.len()));

    // Route on the path, ignoring the query string.
    let path = target
        .split_once('?')
        .map_or(target.as_str(), |(path, _)| path)
        .to_string();

    requests.lock().unwrap().push(RecordedRequest {
        method: method.clone(),
        path: path.clone(),
        body: String::from_utf8_lossy(&body).to_string(),
    });

    let (status, body) = routes.lock().unwrap().get(&path).cloned().unwrap_or((
        404,
        r#"{"errcode":"M_UNRECOGNIZED","error":"Unknown endpoint"}"#.to_string(),
    ));

    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        _ => "Unknown",
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         \r\n\
         {body}",
        body.len()
    );
    stream.write_all(response.as_bytes())?;
    stream.flush()?;
    Ok(())
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}
