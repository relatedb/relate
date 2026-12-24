//! The server half of the loopback kit (see [`super`]'s docs for the
//! client half): the scripted raw-HTTP fixture family and the
//! run-until-stopped capture server, std::net only — the fixtures serve
//! fixed bodies, so a real HTTP stack would be dead weight.
//!
//! Every fixture here serves one fixed response per connection and records
//! what the client sent: the `spawn_*_capturing` variants expose the
//! captured request head (or the whole request) as the server thread's
//! join value, and [`spawn_capture_server`](super::spawn_capture_server)
//! records each request body on a [`CaptureSink`](super::CaptureSink) the
//! test polls until it drops the sink — the shape for a background worker
//! whose request count is not known up front.
//!
//! All public items are re-exported by the parent module, so tests import
//! them from `relate_test_support::loopback` as before — one public path.

use std::borrow::Cow;
use std::io::{BufRead, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::JSON_CONTENT_TYPE;

/// Serve scripted raw HTTP responses on loopback, one body per connection.
/// The server thread's join value is the captured request head of every
/// connection it served, in arrival order.
pub fn spawn_scripted_responses(
    status_line: &'static str,
    bodies: Vec<impl Into<Cow<'static, str>>>,
) -> (std::thread::JoinHandle<Vec<String>>, u16) {
    spawn_bodies(status_line, bodies, serve_head)
}

/// Serve one raw HTTP response on loopback. The server thread's join value
/// is the captured request head of the connection it served.
pub fn spawn_single_response(
    status_line: &'static str,
    body: impl Into<Cow<'static, str>>,
) -> (std::thread::JoinHandle<Vec<String>>, u16) {
    spawn_scripted_responses(status_line, vec![body])
}

/// One scripted answer of [`spawn_scripted_answers`]: a status line, a media
/// type, extra response headers (`Location` for a redirect,
/// `Content-Encoding` for a compressed body) and a body.
pub struct ScriptedAnswer {
    pub status_line: &'static str,
    pub content_type: &'static str,
    pub headers: Vec<(&'static str, &'static str)>,
    pub body: Vec<u8>,
}

impl ScriptedAnswer {
    /// The common shape: a status line, a media type and a body, with no
    /// extra headers.
    pub fn new(
        status_line: &'static str,
        content_type: &'static str,
        body: impl Into<Vec<u8>>,
    ) -> Self {
        Self {
            status_line,
            content_type,
            headers: Vec::new(),
            body: body.into(),
        }
    }

    /// One more response header (a redirect's `Location`, a compressed
    /// body's `Content-Encoding`).
    #[must_use]
    pub fn with_header(mut self, name: &'static str, value: &'static str) -> Self {
        self.headers.push((name, value));
        self
    }
}

/// Serve `answers` in order, one per connection, on loopback — the shape
/// whose answers differ in status or headers ("redirect, then the file"),
/// which the one-status-line [`spawn_scripted_responses`] cannot script. The
/// server thread's join value is the captured request head of every
/// connection it served, in arrival order; it reaps itself at the accept
/// deadline when the client never connects.
pub fn spawn_scripted_answers(
    answers: Vec<ScriptedAnswer>,
) -> (std::thread::JoinHandle<Vec<String>>, u16) {
    let (fixture, port) = spawn_answers_settling(answers);
    (fixture.detach(), port)
}

/// [`spawn_scripted_answers`] returning the settling fixture, for the
/// capturing shapes built on a scripted answer.
fn spawn_answers_settling(answers: Vec<ScriptedAnswer>) -> (CapturingFixture, u16) {
    spawn_scripted_settling(answers, serve_answer)
}

/// Like [`spawn_scripted_responses`], but the returned [`CapturingFixture`]
/// exposes the request head of every connection served, so tests can assert
/// wire-level request details (ADR-0181).
pub fn spawn_scripted_responses_capturing(
    status_line: &'static str,
    bodies: Vec<impl Into<Cow<'static, str>>>,
) -> (CapturingFixture, u16) {
    spawn_bodies_settling(status_line, bodies, serve_head)
}

/// Like [`spawn_scripted_responses_capturing`], but the returned
/// [`CapturedRequests`] fixture exposes the **whole request** — head and
/// body — of every connection served, for suites that assert on request
/// payloads (the push write path's statements and parameters, ADR-0401).
pub fn spawn_scripted_responses_capturing_requests(
    status_line: &'static str,
    bodies: Vec<impl Into<Cow<'static, str>>>,
) -> (CapturedRequests, u16) {
    spawn_bodies_settling(status_line, bodies, serve_request)
}

/// Like [`spawn_single_response`], but captures the request head.
pub fn spawn_single_response_capturing(
    status_line: &'static str,
    body: impl Into<Cow<'static, str>>,
) -> (CapturingFixture, u16) {
    spawn_scripted_responses_capturing(status_line, vec![body])
}

/// Like [`spawn_single_response_capturing`], but the body is raw bytes —
/// the binary fixture a suite serves verbatim (an extension tarball,
/// ADR-0431): the response carries the exact bytes and their length, so
/// no string conversion can corrupt them in transit. One body, one
/// connection; the join value is the captured request head. Serves
/// through the same [`serve_connection`] the scripted fixtures do, with
/// the binary body's octet-stream content type — the one fixed-response
/// dance, not a second copy of it.
pub fn spawn_single_response_bytes_capturing(
    status_line: &'static str,
    body: Vec<u8>,
) -> (CapturingFixture, u16) {
    spawn_answers_settling(vec![ScriptedAnswer::new(
        status_line,
        "application/octet-stream",
        body,
    )])
}

/// Serve one fixed raw HTTP response per request on loopback, running until
/// the returned [`CaptureSink`] is stopped or dropped. Unlike the scripted
/// spawns, the server has no fixed request count: it records every request
/// body it serves, in arrival order, for the sink to expose.
pub fn spawn_capture_server(
    status_line: &'static str,
    body: impl Into<Cow<'static, str>>,
) -> (CaptureSink, u16) {
    spawn_capture_server_with_delay(status_line, body, Duration::ZERO)
}

/// [`spawn_capture_server`] with a per-request response delay: the server
/// sleeps `delay` before it reads the request and answers, so a client that
/// abandons the wait mid-request sees nothing recorded and no answer —
/// the network-latency shape the instant server cannot reproduce (a
/// telemetry drain whose POST outlives a short-lived client, say).
pub fn spawn_capture_server_with_delay(
    status_line: &'static str,
    body: impl Into<Cow<'static, str>>,
    delay: Duration,
) -> (CaptureSink, u16) {
    let body = body.into();
    let (listener, port) = bound_listener();
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let thread = {
        let bodies = Arc::clone(&bodies);
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        // The wait happens before the read and the
                        // response: the delayed shape's client sees
                        // neither a record nor an answer until it
                        // passes — and a zero delay waits nothing.
                        std::thread::sleep(delay);
                        let bodies = &bodies;
                        let _ = serve_connection(
                            &stream,
                            &Response {
                                status_line,
                                content_type: JSON_CONTENT_TYPE,
                                headers: &[],
                                body: body.as_bytes(),
                            },
                            // Record before the response bytes go out.
                            // `push` samples the sink the moment the client
                            // finishes, and the record used to happen after
                            // the write, so the last request was missing.
                            Some(&|served| {
                                bodies.lock().expect("bodies").push(served.body.clone());
                            }),
                        );
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        })
    };
    (
        CaptureSink {
            bodies,
            stop,
            thread: Some(thread),
        },
        port,
    )
}

/// A run-until-stopped capture server (see [`spawn_capture_server`]):
/// records the body of every request it serves. Dropping the sink stops the
/// server and joins its thread.
pub struct CaptureSink {
    bodies: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl CaptureSink {
    /// The request bodies recorded so far, in arrival order.
    pub fn bodies(&self) -> Vec<String> {
        self.bodies.lock().expect("bodies").clone()
    }

    /// Every recorded body parsed as the JSON array it must be, flattened
    /// into its elements — the one statement of the array-body contract
    /// (a `/track` batch body is a JSON array of envelopes) every
    /// capturing suite reads. Panics loudly on a non-JSON body or a
    /// non-array one: a broken capture must fail the test, not pass it.
    /// Behind `wire`, the fixture side whose feature carries the JSON
    /// parser.
    #[cfg(feature = "wire")]
    pub fn json_bodies(&self) -> Vec<serde_json::Value> {
        self.bodies()
            .iter()
            .flat_map(|body| {
                let value: serde_json::Value = serde_json::from_str(body)
                    .unwrap_or_else(|e| panic!("mock received a non-JSON body: {e}: {body}"));
                value
                    .as_array()
                    .expect("a captured body must be a JSON array")
                    .clone()
            })
            .collect()
    }

    /// How many requests the server has recorded so far.
    pub fn request_count(&self) -> usize {
        self.bodies.lock().expect("bodies").len()
    }

    /// Stop the server; the thread exits on its next accept poll (≤ 5 ms)
    /// and is joined on drop. Idempotent.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Drop for CaptureSink {
    fn drop(&mut self) {
        self.stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// A scripted-fixture server and the flag that ends its waiting: `T` is
/// what it records per connection it served, in arrival order — the request
/// head for a [`CapturingFixture`], the whole `(head, body)` request for
/// [`CapturedRequests`]. Join it after the client has exited: no further
/// connection can arrive, so a scripted answer nobody asked for is
/// abandoned at once instead of waiting out the accept deadline (a test
/// asserting "no request was made" is sub-second). Dropping it unjoined
/// detaches the thread, which reaps itself at the accept deadline: a stub a
/// test starts before its client runs stays up. `join` panics when the server
/// thread panicked, so a broken fixture fails the test there instead of
/// surfacing as a misleading captured count.
pub struct Settling<T> {
    thread: std::thread::JoinHandle<Vec<T>>,
    settled: Arc<AtomicBool>,
}

/// The server that records the request head of every connection it served
/// (request line + headers, CRLF-terminated), one entry per connection in
/// arrival order.
pub type CapturingFixture = Settling<String>;

/// The server that records the whole request — head and body — of every
/// connection it served (see [`spawn_scripted_responses_capturing_requests`]).
pub type CapturedRequests = Settling<(String, String)>;

impl<T> Settling<T> {
    fn new(thread: std::thread::JoinHandle<Vec<T>>, settled: Arc<AtomicBool>) -> Self {
        Self { thread, settled }
    }

    /// Settle the fixture and return what it captured.
    pub fn join(self) -> Vec<T> {
        self.settled.store(true, Ordering::Release);
        self.thread.join().expect("scripted server thread")
    }

    /// The bare server thread, for the plain-handle spawn shapes.
    fn detach(self) -> std::thread::JoinHandle<Vec<T>> {
        self.thread
    }
}

/// Bind the loopback listener every fixture shares: ephemeral port,
/// nonblocking so an accept loop can poll a stop flag between attempts,
/// and a panic on bind — a fixture that cannot bind is a broken test
/// environment, not a condition to report.
fn bound_listener() -> (TcpListener, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("local addr").port();
    listener.set_nonblocking(true).expect("nonblocking");
    (listener, port)
}

/// Bind a scripted server and spawn its thread; the fixture's join value
/// is what `serve` returns for every connection it reads, in arrival
/// order — the one scripted-spawn skeleton every scripted shape rides,
/// with the per-connection projection as its only variable.
fn spawn_scripted_settling<A: Send + 'static, T: Send + 'static>(
    answers: Vec<A>,
    serve: impl Fn(&Gate, &A) -> Option<T> + Send + 'static,
) -> (Settling<T>, u16) {
    let (listener, port) = bound_listener();
    let settled = Arc::new(AtomicBool::new(false));
    let gate = Gate {
        listener,
        settled: Arc::clone(&settled),
    };
    let thread = std::thread::spawn(move || {
        answers
            .iter()
            .map_while(|answer| serve(&gate, answer))
            .collect()
    });
    (Settling::new(thread, settled), port)
}

/// The skeleton over the fixed-status shapes: one status line, one body per
/// connection, and `serve` the per-connection projection.
fn spawn_bodies<T: Send + 'static>(
    status_line: &'static str,
    bodies: Vec<impl Into<Cow<'static, str>>>,
    serve: fn(&Gate, &str, &str) -> Option<T>,
) -> (std::thread::JoinHandle<Vec<T>>, u16) {
    let (fixture, port) = spawn_bodies_settling(status_line, bodies, serve);
    (fixture.detach(), port)
}

/// [`spawn_bodies`] returning the settling fixture.
fn spawn_bodies_settling<T: Send + 'static>(
    status_line: &'static str,
    bodies: Vec<impl Into<Cow<'static, str>>>,
    serve: fn(&Gate, &str, &str) -> Option<T>,
) -> (Settling<T>, u16) {
    let bodies: Vec<Cow<'static, str>> = bodies.into_iter().map(Into::into).collect();
    spawn_scripted_settling(bodies, move |gate, body| serve(gate, status_line, body))
}

/// The listener a scripted server thread accepts on, and the flag its owner
/// raises once the client has exited and no further connection can arrive.
struct Gate {
    listener: TcpListener,
    settled: Arc<AtomicBool>,
}

/// One fixed HTTP response: its status line and media type, any extra headers
/// (a redirect's `Location`) and the exact body bytes, their length declared.
/// One value, so two adjacent text arguments cannot be swapped at a call site.
#[derive(Clone, Copy)]
struct Response<'a> {
    status_line: &'a str,
    content_type: &'a str,
    headers: &'a [(&'a str, &'a str)],
    body: &'a [u8],
}

/// One served request: the captured head (request line + headers,
/// CRLF-terminated) and the request body.
struct ServedRequest {
    head: String,
    body: String,
}

/// Serve one connection of a scripted fixture: accept it, read its request,
/// write the response, and return the whole captured request — the
/// `(head, body)` pair. Returns `None` when no connection arrived before
/// the deadline or the peer hung up mid-request, so a test that never
/// connects cannot hang the server thread.
fn serve_request(gate: &Gate, status_line: &str, body: &str) -> Option<(String, String)> {
    serve_response(
        gate,
        &Response {
            status_line,
            content_type: JSON_CONTENT_TYPE,
            headers: &[],
            body: body.as_bytes(),
        },
    )
    .map(|served| (served.head, served.body))
}

/// Serve one [`ScriptedAnswer`] of [`spawn_scripted_answers`]: accept a
/// connection, answer it, and return the captured request head.
fn serve_answer(gate: &Gate, answer: &ScriptedAnswer) -> Option<String> {
    serve_response(
        gate,
        &Response {
            status_line: answer.status_line,
            content_type: answer.content_type,
            headers: &answer.headers,
            body: &answer.body,
        },
    )
    .map(|served| served.head)
}

/// Accept one connection and answer it with `response`: the one
/// accept-and-serve sequence the scripted shapes project from.
fn serve_response(gate: &Gate, response: &Response<'_>) -> Option<ServedRequest> {
    let stream = accept_one(gate)?;
    serve_connection(&stream, response, None)
}

/// The head-only projection of [`serve_request`], for the scripted shapes
/// whose join value is the captured heads.
fn serve_head(gate: &Gate, status_line: &str, body: &str) -> Option<String> {
    serve_request(gate, status_line, body).map(|(head, _)| head)
}

/// Serve one already-accepted connection: force the socket back to blocking
/// mode (on macOS/BSD an accepted socket inherits the listener's O_NONBLOCK
/// flag, and `set_read_timeout` does not make a nonblocking socket block),
/// read the request, write the response, and return the captured head and
/// body. `None` when the peer hung up mid-request.
///
/// The one fixed-response writer every fixture spawn shares — the scripted
/// string fixtures (JSON content type, the body's UTF-8 bytes) and the
/// binary fixture (octet-stream, the body served verbatim, no string
/// conversion in transit) — so the response shape cannot drift between
/// them: `content_type` names the response's media type, `headers` are
/// extra response headers written before it (a redirect's `Location`), and
/// `body` is the exact bytes written after the head, their length declared.
fn serve_connection(
    stream: &TcpStream,
    response: &Response<'_>,
    before_write: Option<&dyn Fn(&ServedRequest)>,
) -> Option<ServedRequest> {
    let Response {
        status_line,
        content_type,
        headers,
        body,
    } = *response;
    stream
        .set_nonblocking(false)
        .expect("blocking accepted socket");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .expect("set write timeout");
    let served = read_request(stream)?;
    if let Some(before_write) = before_write {
        before_write(&served);
    }
    let extra: String = headers
        .iter()
        .map(|(name, value)| format!("{name}: {value}\r\n"))
        .collect();
    let head = format!(
        "HTTP/1.1 {status_line}\r\n{extra}Content-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len(),
    );
    let mut write_half = stream;
    let _ = write_half.write_all(head.as_bytes());
    let _ = write_half.write_all(body);
    Some(served)
}

/// Accept one connection from the nonblocking listener, polling on a 30 s
/// deadline; `None` when the deadline expires or the fixture is settled
/// (the client has exited) with nothing waiting to be accepted. A
/// connection queued before the flag was raised is still accepted: the
/// flag is checked only after an accept found nothing.
fn accept_one(gate: &Gate) -> Option<TcpStream> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match gate.listener.accept() {
            Ok((stream, _)) => return Some(stream),
            // WouldBlock: nothing queued yet. Interrupted and
            // ConnectionAborted: a signal or a peer that hung up before
            // the accept; the next attempt is a fresh accept.
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::WouldBlock | ErrorKind::Interrupted | ErrorKind::ConnectionAborted
                ) =>
            {
                if gate.settled.load(Ordering::Acquire) || Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            // Anything else (descriptor exhaustion, a closed listener) is a broken
            // test environment: fail the test loudly, never poll it away.
            Err(e) => panic!("accept on the scripted listener failed: {e}"),
        }
    }
}

/// Read one request head and its `Content-Length` body; `None` when the peer
/// hangs up first. Returns the head text (request line + headers + the
/// terminating CRLF) and the body for capture. `read_line` and `read_exact`
/// retry `Interrupted` internally, so an error here is a broken connection,
/// not a signal.
fn read_request(stream: &TcpStream) -> Option<ServedRequest> {
    let mut reader = std::io::BufReader::new(stream);
    let mut content_length = 0usize;
    let mut head = String::new();
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => return None,
            Ok(_) => {
                if let Some(rest) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    content_length = rest.trim().parse().unwrap_or(0);
                }
                head.push_str(&line);
                if line == "\r\n" {
                    break;
                }
            }
            Err(_) => return None,
        }
    }
    let mut request_body = vec![0u8; content_length];
    reader.read_exact(&mut request_body).ok()?;
    Some(ServedRequest {
        head,
        body: String::from_utf8_lossy(&request_body).into_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loopback::{exchange, exchange_bytes, split_response};
    use crate::loopback::{header_value, header_values};

    #[test]
    fn scripted_answers_vary_status_and_headers_per_connection() {
        let (_thread, port) = spawn_scripted_answers(vec![
            ScriptedAnswer::new("302 Found", "text/plain", "").with_header("Location", "/moved"),
            ScriptedAnswer::new("200 OK", "text/csv", "rows")
                .with_header("Content-Encoding", "identity"),
        ]);
        let request = b"GET / HTTP/1.1\r\nhost: localhost\r\n\r\n";
        let (status, raw) = exchange_bytes(port, request);
        assert_eq!(status, 302);
        let (head, _) = split_response(&raw);
        assert_eq!(header_value(head, "location"), Some("/moved"));
        let (status, raw) = exchange_bytes(port, request);
        assert_eq!(status, 200);
        let (head, body) = split_response(&raw);
        assert_eq!(header_value(head, "content-encoding"), Some("identity"));
        assert_eq!(body, b"rows");
    }

    #[test]
    fn joining_after_the_client_is_done_abandons_an_unused_answer_at_once() {
        // A client that never connects (a refusal before the fetch) must
        // not hold the join to the accept deadline.
        let (fixture, _port) = spawn_single_response_capturing("200 OK", "unused");
        let started = Instant::now();
        assert!(fixture.join().is_empty());
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "join waited out the accept deadline: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn joining_still_serves_a_connection_queued_before_it() {
        // The flag is read only after an accept found nothing, so a request
        // the client made first is served, not dropped.
        let (fixture, port) = spawn_single_response_capturing("200 OK", "{}");
        let (status, _) = exchange(port, b"POST /x HTTP/1.1\r\nContent-Length: 2\r\n\r\n{}");
        assert_eq!(status, 200);
        assert_eq!(fixture.join().len(), 1);
    }

    #[test]
    fn capturing_fixture_propagates_a_server_panic() {
        let fixture = CapturingFixture::new(
            std::thread::spawn(|| panic!("server boom")),
            Arc::new(AtomicBool::new(false)),
        );
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fixture.join()));
        let payload = result.unwrap_err();
        let msg = payload.downcast_ref::<String>();
        assert!(
            msg.is_some_and(|m| m.contains("scripted server thread")),
            "join must re-raise the server panic, got: {msg:?}"
        );
    }

    #[test]
    fn scripted_server_answers_one_request_per_body() {
        const REQUEST: &[u8] = b"POST /db/neo4j/query/v2 HTTP/1.1\r\nContent-Length: 2\r\n\r\n{}";
        let (h, port) = spawn_scripted_responses("200 OK", vec!["{\"a\":1}", "{\"b\":2}"]);
        for expected in ["{\"a\":1}", "{\"b\":2}"] {
            let (status, resp) = exchange(port, REQUEST);
            assert_eq!(status, 200, "{resp}");
            assert!(resp.ends_with(expected), "{resp}");
        }
        h.join().unwrap();
    }

    #[test]
    fn capture_server_records_bodies_until_stopped() {
        const REQUEST: &[u8] = b"POST /track HTTP/1.1\r\nContent-Length: 7\r\n\r\n[{\"a\":1";
        let (sink, port) = spawn_capture_server("200 OK", "1");
        for _ in 0..2 {
            let (status, resp) = exchange(port, REQUEST);
            assert!(
                status == 200 && resp == "1",
                "the fixed response is served: {resp}"
            );
        }
        assert_eq!(sink.request_count(), 2);
        assert_eq!(sink.bodies(), vec!["[{\"a\":1", "[{\"a\":1"]);
        sink.stop();
        // Stopping is idempotent and the sink still reads back; drop joins
        // the server thread.
        sink.stop();
        assert_eq!(sink.request_count(), 2);
    }

    #[test]
    fn capture_server_drop_stops_and_joins_the_thread() {
        let (sink, port) = spawn_capture_server("200 OK", "1");
        let (status, _) = exchange(port, b"POST / HTTP/1.1\r\nContent-Length: 2\r\n\r\n{}");
        assert_eq!(status, 200);
        assert_eq!(sink.bodies(), vec!["{}"]);
        drop(sink); // must not hang: the accept loop polls the stop flag
    }

    #[test]
    fn capturing_fixture_records_every_request_head() {
        const REQUEST: &[u8] = b"POST /db/neo4j/query/v2 HTTP/1.1\r\n\
                                 Accept: application/json\r\n\
                                 Content-Length: 2\r\n\r\n{}";
        let (fixture, port) = spawn_scripted_responses_capturing("200 OK", vec!["{}", "{}"]);
        for _ in 0..2 {
            let (status, _) = exchange(port, REQUEST);
            assert_eq!(status, 200);
        }
        let heads = fixture.join();
        assert_eq!(heads.len(), 2, "one head per connection: {heads:?}");
        for head in &heads {
            assert!(
                head.starts_with("POST /db/neo4j/query/v2 HTTP/1.1\r\n"),
                "{head:?}"
            );
            assert_eq!(
                header_values(head, "accept"),
                vec!["application/json"],
                "the captured head parses back to its single Accept value: {head:?}"
            );
            assert!(head.ends_with("\r\n\r\n"), "{head:?}");
        }
    }

    /// The binary fixture's response shape: the octet-stream content type,
    /// the body's exact length declared, and the bytes themselves arriving
    /// verbatim (bytes that are not UTF-8, so any string conversion would
    /// corrupt them) — the generalization [`serve_connection`] gives the
    /// bytes fixture, pinned as the tarball-serving contract it is.
    #[test]
    fn bytes_fixture_serves_the_exact_bytes_as_octet_stream() {
        const REQUEST: &[u8] = b"GET /greet-1.2.3.tar.gz HTTP/1.1\r\nhost: localhost\r\n\r\n";
        let body: Vec<u8> = vec![0x1f, 0x8b, 0x00, 0xff, 0x8b, 0x1f];
        let (fixture, port) = spawn_single_response_bytes_capturing("200 OK", body.clone());
        let (status, raw) = exchange_bytes(port, REQUEST);
        assert_eq!(status, 200);
        let (head, served_body) = split_response(&raw);
        assert_eq!(
            header_value(head, "content-type"),
            Some("application/octet-stream"),
            "the binary fixture's content type: {head:?}"
        );
        assert_eq!(header_value(head, "content-length"), Some("6"));
        assert_eq!(
            served_body,
            &body[..],
            "the body bytes must arrive verbatim"
        );
        assert_eq!(fixture.join().len(), 1, "one connection, one head");
    }
}
