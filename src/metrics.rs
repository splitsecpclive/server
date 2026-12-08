//! Prometheus metrics, served over HTTP when `SPLITSECPC_METRICS` is set.
//!
//! Label values are fixed strings in the code: nothing about a player (name,
//! PID, address) can become one.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::{LazyLock, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub const AUTH: &str = "path=\"auth\"";
pub const SECURE: &str = "path=\"secure\"";
pub const PATCHED_TUNNEL: &str = "path=\"patched_tunnel\"";
pub const RACE_TUNNEL: &str = "path=\"race_tunnel\"";

const PATHS: &[&str] = &[AUTH, SECURE, PATCHED_TUNNEL, RACE_TUNNEL];
const SERVICES: &[&str] = &["service=\"auth\"", "service=\"secure\""];

/// Upper bounds in seconds.
const BUCKETS: [f64; 14] = [
    0.0001, 0.00025, 0.0005, 0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5,
];

#[derive(Clone, Copy)]
struct Metric {
    name: &'static str,
    kind: &'static str,
    help: &'static str,
    /// The label sets there are, so that each series exists from the start.
    labels: &'static [&'static str],
}

const fn metric(
    name: &'static str,
    kind: &'static str,
    labels: &'static [&'static str],
    help: &'static str,
) -> Metric {
    Metric {
        name,
        kind,
        help,
        labels,
    }
}

const METRICS: &[Metric] = &[
    metric("splitsecpc_connections", "gauge", SERVICES, "Open game connections, guests included."),
    metric("splitsecpc_lobbies", "gauge", &[""], "Lobbies."),
    metric("splitsecpc_lobby_players", "gauge", &[""], "Players in lobbies."),
    metric("splitsecpc_patched_tunnel_registrations", "gauge", &[""], "Games registered with the patched-game tunnel."),
    metric("splitsecpc_race_tunnel_ports", "gauge", &[""], "Race tunnel ports in use."),
    metric("splitsecpc_replay_bytes", "gauge", &[""], "Bytes of replay files in SPLITSECPC_REPLAY_DIR (counted at start, then as written)."),
    metric("splitsecpc_packets_received_total", "counter", PATHS, "Datagrams received."),
    metric("splitsecpc_packets_sent_total", "counter", PATHS, "Datagrams sent."),
    metric("splitsecpc_received_bytes_total", "counter", PATHS, "UDP payload bytes received."),
    metric("splitsecpc_sent_bytes_total", "counter", PATHS, "UDP payload bytes sent."),
    metric("splitsecpc_send_errors_total", "counter", PATHS, "Failed sends."),
    metric(
        "splitsecpc_dropped_total",
        "counter",
        &[
            "reason=\"rate_limit\"",
            "reason=\"unknown_source\"",
            "reason=\"bad_checksum\"",
            "reason=\"malformed\"",
            "reason=\"bad_signature\"",
            "reason=\"no_destination\"",
            "reason=\"refused_connect\"",
        ],
        "Datagrams turned away. The patched-game tunnel counts only rate_limit.",
    ),
    metric(
        "splitsecpc_race_events_total",
        "counter",
        &["event=\"power_play\"", "event=\"wreck\"", "event=\"takedown\""],
        "What the games said happened in races carried by the race tunnel, AI cars included.",
    ),
    metric(
        "splitsecpc_race_anomalies_total",
        "counter",
        &[
            "kind=\"packet\"",
            "kind=\"bundle\"",
            "kind=\"event_length\"",
            "kind=\"car_number\"",
            "kind=\"steering\"",
        ],
        "Race traffic unlike any seen from a game. It is forwarded all the same.",
    ),
    metric(
        "splitsecpc_logins_total",
        "counter",
        &["result=\"ok\"", "result=\"unknown_name\"", "result=\"rate_limited\"", "result=\"error\""],
        "Login calls. ok means a ticket was issued, not that the password was right.",
    ),
    metric(
        "splitsecpc_account_creations_total",
        "counter",
        &["result=\"ok\"", "result=\"refused\"", "result=\"error\""],
        "Accounts created from the game.",
    ),
    metric(
        "splitsecpc_connections_ended_total",
        "counter",
        &["reason=\"closed\"", "reason=\"timeout\"", "reason=\"replaced\""],
        "Connections ended.",
    ),
    metric("splitsecpc_connections_moved_total", "counter", &[""], "Connections that followed a player to a new address."),
    metric("splitsecpc_retransmits_total", "counter", SERVICES, "Datagrams sent again for want of an acknowledgement."),
    metric("splitsecpc_unimplemented_calls_total", "counter", SERVICES, "Calls answered with an error because they are not known."),
    metric(
        "splitsecpc_client_rtt_seconds",
        "histogram",
        SERVICES,
        "Round trip from the server to a game and back: from a ping or reliable packet to its acknowledgement, resent ones excluded. Includes the game's own delay.",
    ),
    metric("splitsecpc_request_seconds", "histogram", SERVICES, "Time the server takes to handle one datagram, database queries included."),
    metric(
        "splitsecpc_tunnel_forward_seconds",
        "histogram",
        &[PATCHED_TUNNEL, RACE_TUNNEL],
        "Time inside the server from receiving a tunnelled datagram to having sent it on. Network time is not included.",
    ),
    metric("splitsecpc_database_query_seconds", "histogram", &[""], "Time per account database operation, waiting for the connection included."),
];

#[derive(Default, Clone)]
struct Histogram {
    buckets: [u64; BUCKETS.len()],
    count: u64,
    sum: f64,
}

type Key = (&'static str, &'static str);

#[derive(Default)]
struct Registry {
    values: BTreeMap<Key, u64>,
    histograms: BTreeMap<Key, Histogram>,
}

static REGISTRY: LazyLock<Mutex<Registry>> = LazyLock::new(Mutex::default);

fn registry() -> std::sync::MutexGuard<'static, Registry> {
    // Counting must not take the server down after a panic elsewhere.
    REGISTRY.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn add(name: &'static str, labels: &'static str, amount: u64) {
    *registry().values.entry((name, labels)).or_default() += amount;
}

/// Lowers a gauge, never below zero.
pub fn subtract(name: &'static str, labels: &'static str, amount: u64) {
    let mut registry = registry();
    let value = registry.values.entry((name, labels)).or_default();
    *value = value.saturating_sub(amount);
}

pub fn count(name: &'static str, labels: &'static str) {
    add(name, labels, 1);
}

pub fn set(name: &'static str, labels: &'static str, value: usize) {
    registry().values.insert((name, labels), value as u64);
}

pub fn observe(name: &'static str, labels: &'static str, duration: Duration) {
    let seconds = duration.as_secs_f64();
    let mut registry = registry();
    let histogram = registry.histograms.entry((name, labels)).or_default();
    histogram.count += 1;
    histogram.sum += seconds;
    if let Some(at) = BUCKETS.iter().position(|&bound| seconds <= bound) {
        histogram.buckets[at] += 1;
    }
}

/// Observes how long it lived.
pub struct Timer(&'static str, &'static str, Instant);

impl Timer {
    pub fn start(name: &'static str, labels: &'static str) -> Self {
        Timer(name, labels, Instant::now())
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        observe(self.0, self.1, self.2.elapsed());
    }
}

pub fn received(path: &'static str, bytes: usize) {
    count("splitsecpc_packets_received_total", path);
    add("splitsecpc_received_bytes_total", path, bytes as u64);
}

/// Counts the outcome of a `send_to`.
pub fn sent(path: &'static str, result: &io::Result<usize>) {
    match result {
        Ok(bytes) => {
            count("splitsecpc_packets_sent_total", path);
            add("splitsecpc_sent_bytes_total", path, *bytes as u64);
        }
        Err(_) => count("splitsecpc_send_errors_total", path),
    }
}

pub fn dropped(reason: &'static str) {
    count("splitsecpc_dropped_total", reason);
}

fn braces(labels: &str) -> String {
    if labels.is_empty() {
        String::new()
    } else {
        format!("{{{labels}}}")
    }
}

pub fn render() -> String {
    let mut out = format!(
        "# HELP splitsecpc_build_info The running version.\n# TYPE splitsecpc_build_info gauge\nsplitsecpc_build_info{{version=\"{}\",commit=\"{}\"}} 1\n",
        env!("CARGO_PKG_VERSION"),
        option_env!("SPLITSECPC_COMMIT").unwrap_or("unknown"),
    );
    let registry = registry();
    for m in METRICS {
        let name = m.name;
        let _ = writeln!(out, "# HELP {name} {}\n# TYPE {name} {}", m.help, m.kind);
        for &labels in m.labels {
            if m.kind != "histogram" {
                let value = registry.values.get(&(name, labels)).copied().unwrap_or(0);
                let _ = writeln!(out, "{name}{} {value}", braces(labels));
                continue;
            }
            let histogram = registry
                .histograms
                .get(&(name, labels))
                .cloned()
                .unwrap_or_default();
            let comma = if labels.is_empty() { "" } else { "," };
            let mut total = 0;
            for (bound, here) in BUCKETS.iter().zip(histogram.buckets) {
                total += here;
                let _ = writeln!(
                    out,
                    "{name}_bucket{{{labels}{comma}le=\"{bound}\"}} {total}"
                );
            }
            let _ = writeln!(
                out,
                "{name}_bucket{{{labels}{comma}le=\"+Inf\"}} {}\n{name}_sum{} {}\n{name}_count{} {}",
                histogram.count,
                braces(labels),
                histogram.sum,
                braces(labels),
                histogram.count
            );
        }
    }
    out
}

fn answer(stream: TcpStream) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    let mut reader = BufReader::new((&stream).take(8192));
    let mut request = String::new();
    reader.read_line(&mut request)?;
    // The headers have to be read, or closing may reset the connection.
    let mut header = String::new();
    while reader.read_line(&mut header)? > 2 {
        header.clear();
    }
    let (status, body) = if request.starts_with("GET /metrics ") {
        ("200 OK", render())
    } else if request.starts_with("GET /health ") {
        match crate::health::status() {
            None => ("200 OK", "ok\n".to_string()),
            Some(problem) => ("503 Service Unavailable", problem + "\n"),
        }
    } else {
        ("404 Not Found", String::new())
    };
    write!(
        &stream,
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; version=0.0.4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

/// Serves `/metrics` and `/health`, one request at a time. There is no
/// authentication: expose `/health` alone, never the port itself.
pub fn serve(listen: impl ToSocketAddrs) -> io::Result<SocketAddr> {
    let listener = TcpListener::bind(listen)?;
    let address = listener.local_addr()?;
    thread::spawn(move || {
        for stream in listener.incoming() {
            if let Err(error) = stream.and_then(answer) {
                log_warn!("Metrics: {error}");
            }
        }
    });
    Ok(address)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The value of a single series, whose line is `name{labels} value`.
    fn at_least(reply: &str, series: &str) -> u64 {
        reply
            .lines()
            .find_map(|line| line.strip_prefix(series))
            .and_then(|value| value.trim().parse().ok())
            .unwrap_or_else(|| panic!("{series} is missing"))
    }

    #[test]
    fn serves_every_series_over_http() {
        count("splitsecpc_retransmits_total", SERVICES[0]);
        observe(
            "splitsecpc_database_query_seconds",
            "",
            Duration::from_millis(3),
        );
        let address = serve("127.0.0.1:0").unwrap();
        let mut stream = TcpStream::connect(address).unwrap();
        stream
            .write_all(b"GET /metrics HTTP/1.1\r\nHost: x\r\n\r\n")
            .unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).unwrap();
        assert!(reply.starts_with("HTTP/1.1 200"));
        // Other tests share these counters and may have added to them.
        assert!(at_least(&reply, "splitsecpc_retransmits_total{service=\"auth\"} ") >= 1);
        assert!(
            at_least(
                &reply,
                "splitsecpc_database_query_seconds_bucket{le=\"0.005\"} "
            ) >= 1
        );
        assert!(reply.contains("splitsecpc_packets_sent_total{path=\"race_tunnel\"}"));
    }
}
