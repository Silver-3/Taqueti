//! A minimal HTTP server standing in for a homeserver in tests.
//!
//! Serves canned JSON responses from a route table on `127.0.0.1` and records
//! every request, so discovery, login, and device flows can be exercised
//! without a real homeserver. Unrouted paths answer `404 M_UNRECOGNIZED`.

use std::{
    collections::{HashMap, VecDeque},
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
    sequences: Arc<Mutex<HashMap<String, VecDeque<Route>>>>,
    prefixes: Arc<Mutex<Vec<(String, Route)>>>,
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
        let sequences = Arc::new(Mutex::new(HashMap::new()));
        let prefixes = Arc::new(Mutex::new(Vec::new()));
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

        let (loop_routes, loop_sequences, loop_prefixes, loop_requests, loop_shutdown) = (
            routes.clone(),
            sequences.clone(),
            prefixes.clone(),
            requests.clone(),
            shutdown.clone(),
        );
        let thread = thread::spawn(move || {
            while !loop_shutdown.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let (routes, sequences, prefixes, requests) = (
                            loop_routes.clone(),
                            loop_sequences.clone(),
                            loop_prefixes.clone(),
                            loop_requests.clone(),
                        );
                        thread::spawn(move || {
                            let _ = handle_connection(
                                stream, &routes, &sequences, &prefixes, &requests,
                            );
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
            sequences,
            prefixes,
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

    /// Answer consecutive requests to `path` from `responses`: each request
    /// consumes the next entry, and the last one sticks once the list runs
    /// out. For flows whose answer depends on how often the server was
    /// asked — interactive-auth retries, for example. Takes precedence over
    /// [`MockHomeserver::route`] for the same path.
    pub fn route_sequence(&self, path: &str, responses: Vec<(u16, String)>) {
        self.sequences
            .lock()
            .unwrap()
            .insert(path.to_string(), VecDeque::from(responses));
    }

    /// Answer every request whose path starts with `prefix` — for endpoints
    /// whose URL carries a locally-generated piece the test cannot predict,
    /// like the transaction ID of a send. Checked after exact routes and
    /// sequences; among prefixes, the most recently registered match wins.
    pub fn route_prefix(&self, prefix: &str, status: u16, body: &str) {
        self.prefixes
            .lock()
            .unwrap()
            .push((prefix.to_string(), (status, body.to_string())));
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
    sequences: &Mutex<HashMap<String, VecDeque<Route>>>,
    prefixes: &Mutex<Vec<(String, Route)>>,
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

    // Sequenced paths answer from their queue first; the queue's last
    // response sticks once it runs out.
    let sequenced = {
        let mut sequences = sequences.lock().unwrap();
        sequences.get_mut(&path).and_then(|queue| {
            if queue.len() > 1 {
                queue.pop_front()
            } else {
                queue.front().cloned()
            }
        })
    };
    // Prefix routes cover endpoints with unpredictable path tails; the
    // most recently registered match wins.
    let prefixed = prefixes
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|(prefix, _)| path.starts_with(prefix.as_str()))
        .map(|(_, route)| route.clone());
    let (status, body) = sequenced
        .or_else(|| routes.lock().unwrap().get(&path).cloned())
        .or(prefixed)
        .unwrap_or((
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

/// Simulate the browser half of an SSO flow: take the `redirectUrl` query
/// parameter from a homeserver SSO redirect URL and visit it with
/// `login_token` appended, the way an identity provider sends the user back
/// to the app after a successful sign-in.
///
/// Async on purpose: the SDK's loopback redirect server runs as a tokio
/// task, so blocking io here would starve it on a current-thread runtime.
pub async fn complete_sso_redirect(sso_url: &str, login_token: &str) -> std::io::Result<()> {
    let redirect_url = extract_query_param(sso_url, "redirectUrl")
        .ok_or_else(|| std::io::Error::other("SSO URL has no redirectUrl"))?;

    // The redirect target is always the SDK's loopback server: plain http on
    // 127.0.0.1 with an optional port and path.
    let without_scheme = redirect_url
        .strip_prefix("http://")
        .ok_or_else(|| std::io::Error::other("redirectUrl is not plain http"))?;
    let (authority, path) = match without_scheme.split_once('/') {
        Some((authority, path)) => (authority, format!("/{path}")),
        None => (without_scheme, "/".to_string()),
    };
    let (host, port) = match authority.split_once(':') {
        Some((host, port)) => {
            let port = port
                .parse::<u16>()
                .map_err(|source| std::io::Error::new(std::io::ErrorKind::InvalidInput, source))?;
            (host, port)
        }
        None => (authority, 80),
    };

    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpStream,
        time::timeout,
    };

    let mut stream = TcpStream::connect((host, port)).await?;
    stream
        .write_all(
            format!(
                "GET {path}?loginToken={login_token} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )
        .await?;
    let mut response = Vec::new();
    timeout(Duration::from_secs(5), stream.read_to_end(&mut response))
        .await
        .map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::TimedOut, "redirect never answered")
        })??;
    Ok(())
}

fn extract_query_param(url: &str, name: &str) -> Option<String> {
    let query = url.split_once('?')?.1;
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key == name).then(|| percent_decode(value))
    })
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                out.push(u8::from_str_radix(hex, 16).unwrap_or(b'%'));
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A client signed in as `@alice:example.org` on device `DEV1`, talking to
/// `base_url` with in-memory storage — the standard setup for tests that
/// exercise session flows without touching disk.
pub async fn signed_in_client(base_url: &str) -> matrix_sdk::Client {
    use matrix_sdk::{SessionMeta, SessionTokens, authentication::matrix::MatrixSession};
    use ruma::{owned_device_id, owned_user_id};

    let client = matrix_sdk::Client::builder()
        .homeserver_url(base_url)
        .build()
        .await
        .expect("build test client");
    client
        .restore_session(MatrixSession {
            meta: SessionMeta {
                user_id: owned_user_id!("@alice:example.org"),
                device_id: owned_device_id!("DEV1"),
            },
            tokens: SessionTokens {
                access_token: "s3cret".to_string(),
                refresh_token: None,
            },
        })
        .await
        .expect("restore test session");
    client
}
