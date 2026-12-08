//! OpenTelemetry traces over OTLP/HTTP with JSON, without an SDK: one server span per game call
//! and a child span per database query made while answering it.
//!
//! Off unless `OTEL_EXPORTER_OTLP_ENDPOINT` is set (plain `http://` only: the collector is
//! in-cluster), with the standard `OTEL_SERVICE_NAME` and `OTEL_RESOURCE_ATTRIBUTES`. Polls are
//! left out unless `SPLITSECPC_TRACE_POLLS=1`: a game in a lobby polls twice a second.
//!
//! Spans carry fixed strings and numbers only: the call's name from `describe::call`, its protocol
//! and method numbers, the outcome. Never a name, a parameter, an address or a key, like the
//! metrics' labels.

use std::cell::RefCell;
use std::fmt::Write as _;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Finished spans waiting for the exporter; past this, new ones are dropped.
const QUEUE: usize = 4096;
/// Spans sent in one request at most.
const BATCH: usize = 512;
/// How long the exporter gathers more spans after the first before sending.
const GATHER: Duration = Duration::from_secs(2);
const TIMEOUT: Duration = Duration::from_secs(3);

/// The span kinds OTLP numbers.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Server = 2,
    Client = 3,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Str(&'static str),
    Int(i64),
    Bool(bool),
}

#[derive(Debug)]
struct Finished {
    trace: [u8; 16],
    id: [u8; 8],
    parent: Option<[u8; 8]>,
    name: &'static str,
    kind: Kind,
    start: u128,
    end: u128,
    attributes: Vec<(&'static str, Value)>,
    error: bool,
}

struct Exporter {
    queue: SyncSender<Finished>,
    trace_polls: bool,
}

static EXPORTER: OnceLock<Option<Exporter>> = OnceLock::new();

thread_local! {
    /// The open spans on this thread, innermost last: (trace, span).
    static OPEN: RefCell<Vec<([u8; 16], [u8; 8])>> = const { RefCell::new(Vec::new()) };
}

/// Starts the exporter if an endpoint is configured. Call once at start-up; spans started before
/// (or without) it are not recorded.
pub fn init() {
    EXPORTER.get_or_init(|| {
        let endpoint = std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT")
            .ok()
            .filter(|endpoint| !endpoint.trim().is_empty())?;
        let Some(target) = Target::parse(endpoint.trim()) else {
            log_warn!("Traces: OTEL_EXPORTER_OTLP_ENDPOINT must be http://host:port[/path]; traces are off");
            return None;
        };
        let resource = resource(
            &std::env::var("OTEL_SERVICE_NAME").unwrap_or_else(|_| "splitsecpclive".into()),
            &std::env::var("OTEL_RESOURCE_ATTRIBUTES").unwrap_or_default(),
        );
        let (queue, spans) = sync_channel(QUEUE);
        thread::Builder::new()
            .name("traces".into())
            .spawn(move || export(spans, target, resource))
            .ok()?;
        log_info!("Traces: sending to {}", target_host(&endpoint));
        Some(Exporter {
            queue,
            trace_polls: std::env::var("SPLITSECPC_TRACE_POLLS").as_deref() == Ok("1"),
        })
    });
}

/// The host part only, for the start-up line.
fn target_host(endpoint: &str) -> &str {
    endpoint
        .trim_start_matches("http://")
        .split('/')
        .next()
        .unwrap_or("")
}

fn exporter() -> Option<&'static Exporter> {
    EXPORTER.get().and_then(Option::as_ref)
}

/// Whether a poll should get a span.
pub fn polls_traced() -> bool {
    exporter().is_some_and(|exporter| exporter.trace_polls)
}

/// An open span; it ends, and is queued, when dropped.
pub struct Span {
    open: Option<Open>,
}

struct Open {
    trace: [u8; 16],
    id: [u8; 8],
    parent: Option<[u8; 8]>,
    name: &'static str,
    kind: Kind,
    start: u128,
    started: Instant,
    attributes: Vec<(&'static str, Value)>,
    error: bool,
}

impl Span {
    /// A new trace's root span. Does nothing while traces are off.
    pub fn root(name: &'static str, kind: Kind) -> Span {
        if exporter().is_none() {
            return Span { open: None };
        }
        Span::begin(random(), None, name, kind)
    }

    /// A span inside the innermost open one on this thread; nothing when there is none, so work
    /// outside a game call is not traced.
    pub fn child(name: &'static str, kind: Kind) -> Span {
        let parent = OPEN.with(|open| open.borrow().last().copied());
        match parent {
            Some((trace, parent)) if exporter().is_some() => {
                Span::begin(trace, Some(parent), name, kind)
            }
            _ => Span { open: None },
        }
    }

    fn begin(trace: [u8; 16], parent: Option<[u8; 8]>, name: &'static str, kind: Kind) -> Span {
        let id = random();
        OPEN.with(|open| open.borrow_mut().push((trace, id)));
        Span {
            open: Some(Open {
                trace,
                id,
                parent,
                name,
                kind,
                start: unix_nanos(),
                started: Instant::now(),
                attributes: Vec::new(),
                error: false,
            }),
        }
    }

    pub fn set(&mut self, key: &'static str, value: Value) {
        if let Some(open) = &mut self.open {
            open.attributes.push((key, value));
        }
    }

    pub fn set_error(&mut self) {
        if let Some(open) = &mut self.open {
            open.error = true;
        }
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        let Some(open) = self.open.take() else {
            return;
        };
        OPEN.with(|stack| {
            let mut stack = stack.borrow_mut();
            if let Some(at) = stack.iter().rposition(|&(_, id)| id == open.id) {
                stack.remove(at);
            }
        });
        let Some(exporter) = exporter() else {
            return;
        };
        let finished = Finished {
            trace: open.trace,
            id: open.id,
            parent: open.parent,
            name: open.name,
            kind: open.kind,
            start: open.start,
            end: open.start + open.started.elapsed().as_nanos(),
            attributes: open.attributes,
            error: open.error,
        };
        if let Err(TrySendError::Full(_)) = exporter.queue.try_send(finished) {
            crate::metrics::count("splitsecpc_trace_spans_dropped_total", "");
        }
    }
}

fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0; N];
    // An all-zero ID is invalid in OTLP; getrandom failing is the only way to get one.
    if getrandom::fill(&mut bytes).is_err() || bytes.iter().all(|&b| b == 0) {
        bytes[N - 1] = 1;
    }
    bytes
}

fn unix_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_nanos())
        .unwrap_or(0)
}

#[derive(Clone, Debug, PartialEq)]
struct Target {
    host: String,
    port: u16,
    path: String,
}

impl Target {
    /// `OTEL_EXPORTER_OTLP_ENDPOINT` is the base: traces go to its `/v1/traces`.
    fn parse(endpoint: &str) -> Option<Target> {
        let rest = endpoint.strip_prefix("http://")?;
        let (authority, path) = rest.split_once('/').map_or((rest, ""), |(a, p)| (a, p));
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port)) => (host, port.parse().ok()?),
            None => (authority, 80),
        };
        if host.is_empty() {
            return None;
        }
        let base = path.trim_end_matches('/');
        let path = if base.is_empty() {
            "/v1/traces".to_string()
        } else {
            format!("/{base}/v1/traces")
        };
        Some(Target {
            host: host.to_string(),
            port,
            path,
        })
    }
}

/// The resource part of every request: the service name and the configured attributes.
fn resource(service: &str, attributes: &str) -> String {
    let mut out = String::from("{\"attributes\":[");
    let mut pairs = vec![("service.name".to_string(), service.to_string())];
    for pair in attributes.split(',') {
        if let Some((key, value)) = pair.split_once('=') {
            let key = key.trim();
            if !key.is_empty() && key != "service.name" {
                pairs.push((key.to_string(), value.trim().to_string()));
            }
        }
    }
    for (i, (key, value)) in pairs.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(
            out,
            "{{\"key\":{},\"value\":{{\"stringValue\":{}}}}}",
            quote(key),
            quote(value)
        );
    }
    out.push_str("]}");
    out
}

fn quote(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_else(|_| "\"\"".into())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

/// One `ExportTraceServiceRequest` in OTLP/JSON.
fn body(resource: &str, spans: &[Finished]) -> String {
    let mut out = format!(
        "{{\"resourceSpans\":[{{\"resource\":{resource},\"scopeSpans\":[{{\"scope\":{{\"name\":\"splitsecpclive\"}},\"spans\":["
    );
    for (i, span) in spans.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(
            out,
            "{{\"traceId\":\"{}\",\"spanId\":\"{}\"",
            hex(&span.trace),
            hex(&span.id)
        );
        if let Some(parent) = span.parent {
            let _ = write!(out, ",\"parentSpanId\":\"{}\"", hex(&parent));
        }
        let _ = write!(
            out,
            ",\"name\":{},\"kind\":{},\"startTimeUnixNano\":\"{}\",\"endTimeUnixNano\":\"{}\",\"attributes\":[",
            quote(span.name),
            span.kind as u8,
            span.start,
            span.end
        );
        for (j, (key, value)) in span.attributes.iter().enumerate() {
            if j > 0 {
                out.push(',');
            }
            let value = match value {
                Value::Str(text) => format!("{{\"stringValue\":{}}}", quote(text)),
                Value::Int(number) => format!("{{\"intValue\":\"{number}\"}}"),
                Value::Bool(flag) => format!("{{\"boolValue\":{flag}}}"),
            };
            let _ = write!(out, "{{\"key\":{},\"value\":{value}}}", quote(key));
        }
        out.push(']');
        if span.error {
            out.push_str(",\"status\":{\"code\":2}");
        }
        out.push('}');
    }
    out.push_str("]}]}]}");
    out
}

/// The exporter thread: waits for a span (blocking, no timer while idle), gathers what follows
/// for a moment, and sends the batch.
fn export(spans: Receiver<Finished>, target: Target, resource: String) {
    let mut failing = false;
    while let Ok(first) = spans.recv() {
        let mut batch = vec![first];
        let deadline = Instant::now() + GATHER;
        while batch.len() < BATCH {
            let left = deadline.saturating_duration_since(Instant::now());
            match spans.recv_timeout(left) {
                Ok(span) => batch.push(span),
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        match send(&target, &body(&resource, &batch)) {
            Ok(()) => {
                if failing {
                    log_info!("Traces: the collector answers again");
                }
                failing = false;
            }
            Err(error) => {
                // Once per outage, not once per batch.
                if !failing {
                    log_warn!("Traces: sending failed, spans are dropped until it works: {error}");
                }
                failing = true;
                crate::metrics::count("splitsecpc_trace_export_errors_total", "");
            }
        }
    }
}

fn send(target: &Target, body: &str) -> Result<(), String> {
    let address = (target.host.as_str(), target.port)
        .to_socket_addrs()
        .map_err(|e| e.to_string())?
        .next()
        .ok_or("the collector's name does not resolve")?;
    let mut stream = TcpStream::connect_timeout(&address, TIMEOUT).map_err(|e| e.to_string())?;
    stream
        .set_read_timeout(Some(TIMEOUT))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(TIMEOUT))
        .map_err(|e| e.to_string())?;
    let request = format!(
        "POST {} HTTP/1.1\r\nHost: {}:{}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        target.path,
        target.host,
        target.port,
        body.len()
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|e| e.to_string())?;
    let mut answer = [0u8; 64];
    let read = stream.read(&mut answer).map_err(|e| e.to_string())?;
    let status = String::from_utf8_lossy(&answer[..read]);
    let code = status.split(' ').nth(1).unwrap_or("");
    if code.starts_with('2') {
        Ok(())
    } else {
        Err(format!("the collector answered {code}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_endpoint_like_the_otel_sdks() {
        assert_eq!(
            Target::parse("http://otel-collector.monitoring:4318"),
            Some(Target {
                host: "otel-collector.monitoring".into(),
                port: 4318,
                path: "/v1/traces".into()
            })
        );
        assert_eq!(
            Target::parse("http://collector/otlp/").unwrap().path,
            "/otlp/v1/traces"
        );
        assert_eq!(Target::parse("http://collector").unwrap().port, 80);
        // No TLS: the collector is in-cluster.
        assert_eq!(Target::parse("https://collector:4318"), None);
        assert_eq!(Target::parse("http://:4318"), None);
    }

    #[test]
    fn writes_otlp_json() {
        let span = Finished {
            trace: [0xab; 16],
            id: [0x01; 8],
            parent: Some([0x02; 8]),
            name: "signing in",
            kind: Kind::Server,
            start: 1_700_000_000_000_000_000,
            end: 1_700_000_000_005_000_000,
            attributes: vec![
                ("rpc.method_id", Value::Int(1)),
                ("splitsecpc.poll", Value::Bool(false)),
                ("splitsecpc.service", Value::Str("auth")),
            ],
            error: true,
        };
        let json: serde_json::Value = serde_json::from_str(&body(
            &resource(
                "splitsecpclive",
                "deployment.environment=production, service.name=ignored",
            ),
            &[span],
        ))
        .unwrap();
        let resource = &json["resourceSpans"][0]["resource"]["attributes"];
        assert_eq!(resource[0]["value"]["stringValue"], "splitsecpclive");
        assert_eq!(resource[1]["key"], "deployment.environment");
        assert_eq!(resource.as_array().unwrap().len(), 2);
        let span = &json["resourceSpans"][0]["scopeSpans"][0]["spans"][0];
        assert_eq!(span["traceId"], "ab".repeat(16));
        assert_eq!(span["spanId"], "0101010101010101");
        assert_eq!(span["parentSpanId"], "0202020202020202");
        assert_eq!(span["kind"], 2);
        assert_eq!(span["startTimeUnixNano"], "1700000000000000000");
        assert_eq!(span["attributes"][0]["value"]["intValue"], "1");
        assert_eq!(span["attributes"][1]["value"]["boolValue"], false);
        assert_eq!(span["attributes"][2]["value"]["stringValue"], "auth");
        assert_eq!(span["status"]["code"], 2);
    }

    #[test]
    fn posts_to_the_collector_and_reads_its_answer() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let collector = thread::spawn(move || {
            let mut answers = Vec::new();
            for status in ["200 OK", "503 Service Unavailable"] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = Vec::new();
                let mut buffer = [0u8; 4096];
                // Until the whole body is in: the headers say how long it is.
                loop {
                    let read = stream.read(&mut buffer).unwrap();
                    request.extend_from_slice(&buffer[..read]);
                    let text = String::from_utf8_lossy(&request);
                    if let Some((head, body)) = text.split_once("\r\n\r\n") {
                        let length: usize = head
                            .lines()
                            .find_map(|line| line.strip_prefix("Content-Length: "))
                            .unwrap()
                            .parse()
                            .unwrap();
                        if body.len() >= length {
                            break;
                        }
                    }
                }
                stream
                    .write_all(format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n").as_bytes())
                    .unwrap();
                answers.push(String::from_utf8(request).unwrap());
            }
            answers
        });
        let target = Target::parse(&format!("http://127.0.0.1:{port}")).unwrap();
        assert_eq!(send(&target, "{\"resourceSpans\":[]}"), Ok(()));
        assert_eq!(
            send(&target, "{}"),
            Err("the collector answered 503".into())
        );
        let requests = collector.join().unwrap();
        assert!(requests[0].starts_with("POST /v1/traces HTTP/1.1\r\n"));
        assert!(requests[0].contains("Content-Type: application/json\r\n"));
        assert!(requests[0].ends_with("\r\n\r\n{\"resourceSpans\":[]}"));
    }

    #[test]
    fn spans_do_nothing_while_traces_are_off() {
        // No exporter is set up in tests: nothing is recorded, nothing is left open.
        let mut span = Span::root("signing in", Kind::Server);
        span.set("rpc.method_id", Value::Int(1));
        let child = Span::child("database query", Kind::Client);
        assert!(span.open.is_none() && child.open.is_none());
        drop(child);
        drop(span);
        OPEN.with(|open| assert!(open.borrow().is_empty()));
    }
}
