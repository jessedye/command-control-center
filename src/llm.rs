//! LLM router source (`llm LABEL URL [KEYFILE]`): one poll of a spark-shim style router lists
//! every inference server behind it: the box it runs on, the models it serves, the
//! conversations the router has pinned to it, and its token rates.
//!
//! Three read-only GETs per sample, the same ones the router's own dashboards make:
//! `/v1/spark/telemetry` (upstreams, health, nodes, sticky conversations, routing counters),
//! `/metrics` (each engine's own Prometheus counters, re-exported with a `spark_upstream` label,
//! so rates match what the box's station tab measures) and `/v1/spark/models` (which models are
//! active, so a stopped standby replica is not reported as down). Only the telemetry is required.
//!
//! The router is usually HTTPS, so the requests go through `curl`, like `ssh` and `kubectl` for the
//! other sources. The key is read from KEYFILE at each sample and handed to curl on stdin
//! (`--header @-`), never on its command line, where any local user could read it.

use crate::collect::run_bounded;
use crate::inference::{self, Baseline, Counter, Metrics};
use crate::snapshot::{InferenceSession, LlmRouter, LlmUpstream, UpstreamState};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

const MAX_BYTES: usize = 4 * 1024 * 1024;
/// More upstreams than any real router has; a response past it is refused before any work.
const MAX_UPSTREAMS: usize = 256;
const FETCH_TIMEOUT_SECS: u64 = 5;
/// spark-shim re-serves each engine's metrics from a copy it refreshes every 3 s, so most 1 s polls
/// return the copy already seen. A repeat within this long of the last change carries no news and
/// counts as a missed scrape, so the rate windows span real updates instead of swinging between
/// one and two refreshes per 5 s window. Unchanged past it, the engine is simply idle.
const CACHE_REPEAT_SECS: f64 = 4.0;

#[derive(Clone, Debug, PartialEq)]
pub struct LlmSpec {
    pub label: String,
    /// Base URL without a trailing slash, `http://` or `https://`.
    pub url: String,
    pub key_file: Option<String>,
    /// (address, station label) for every SSH station, so an upstream on 192.0.2.4 reads `DGX2`.
    pub stations: Vec<(String, String)>,
}

/// Tab bar name for a router.
pub fn tab_name(label: &str) -> String {
    format!("LLM:{label}")
}

/// Check and normalize a router URL: http(s) only, a host, no embedded credentials (the key
/// belongs in KEYFILE, never in a URL that lands in shell history and process lists). Errors never
/// echo the value, which may carry exactly such credentials.
pub fn normalize_url(raw: &str) -> Result<String, String> {
    let url = raw.trim().trim_end_matches('/');
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .ok_or_else(|| "router URL must start with http:// or https://".to_string())?;
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() {
        return Err("router URL has no host".to_string());
    }
    if authority.contains('@') {
        return Err("router URL must not embed credentials; put the key in a KEYFILE".to_string());
    }
    if url.chars().any(|c| c.is_control() || c.is_whitespace()) || url.contains(['?', '#']) {
        return Err("router URL must be a plain base URL (no spaces, query or fragment)".to_string());
    }
    Ok(url.to_string())
}

/// The host part of an ssh destination (`user@host`, `[::1]`), for matching router nodes.
pub fn station_address(destination: &str) -> String {
    let host = destination.rsplit('@').next().unwrap_or(destination);
    host.trim_matches(['[', ']']).to_string()
}

pub struct LlmCollector {
    spec: LlmSpec,
    /// Rates from engine counters (via /metrics) and from the router's own per-upstream counters
    /// (via the telemetry) keep separate histories, each timed by its own response.
    baseline: Baseline,
    prev_engine_at: Option<Instant>,
    router_baseline: Baseline,
    prev_router_at: Option<Instant>,
    /// Engine family each upstream's metrics have shown (by full URL, so a new route on the same
    /// address starts fresh), so a scrape that misses them is a gap (rates held briefly) rather
    /// than a switch to the router's own request-end counters.
    engines: HashMap<String, &'static str>,
    /// Per upstream: the last counter values seen and when they last changed (seconds).
    seen: HashMap<String, ([Option<u64>; 5], f64)>,
    started: Instant,
}

impl LlmCollector {
    pub fn new(spec: LlmSpec) -> Self {
        Self {
            spec,
            baseline: Baseline::new(),
            prev_engine_at: None,
            router_baseline: Baseline::new(),
            prev_router_at: None,
            engines: HashMap::new(),
            seen: HashMap::new(),
            started: Instant::now(),
        }
    }

    pub fn sample(&mut self) -> Result<LlmRouter, String> {
        let key = match &self.spec.key_file {
            Some(path) => Some(read_key(path)?),
            None => None,
        };
        let base = self.spec.url.as_str();
        let key = key.as_deref();
        // Each response is timed when it arrives: the counters come from /metrics (or, without
        // engine metrics, the telemetry), and a slow catalog must not stretch their interval.
        let timed = |path: &str, accept: &str| (fetch(&format!("{base}{path}"), key, accept), Instant::now());
        let ((telemetry, telemetry_at), (metrics, metrics_at), catalog) = std::thread::scope(|scope| {
            let metrics = scope.spawn(|| timed("/metrics", "text/plain"));
            let catalog = scope.spawn(|| timed("/v1/spark/models", "application/json").0);
            let telemetry = timed("/v1/spark/telemetry", "application/json");
            let panicked = || Err("request thread panicked".to_string());
            let metrics = metrics.join().unwrap_or_else(|_| (panicked(), Instant::now()));
            (telemetry, metrics, catalog.join().unwrap_or_else(|_| panicked()))
        });
        let telemetry = telemetry.map_err(|e| format!("telemetry: {e}"))?;
        let mut notes = Vec::new();
        let metrics = metrics.map_err(|e| notes.push(format!("metrics: {e}"))).ok();
        let catalog = catalog.map_err(|e| notes.push(format!("models: {e}"))).ok();
        let (mut router, counters) =
            build(&self.spec, &mut self.engines, &telemetry, metrics.as_deref(), catalog.as_deref())?;
        router.notes.extend(notes);
        // Each counter source on its own clock and history: a slow response on one must not
        // stretch the other's interval, and a counter that changes source starts afresh. Only the
        // engine counters come from the router's periodically refreshed copy (CACHE_REPEAT_SECS).
        let mut sessions: Vec<Option<InferenceSession>> = vec![None; counters.len()];
        for from_engine in [true, false] {
            let (baseline, prev_at, at) = if from_engine {
                (&mut self.baseline, &mut self.prev_engine_at, metrics_at)
            } else {
                (&mut self.router_baseline, &mut self.prev_router_at, telemetry_at)
            };
            let index: Vec<usize> = (0..counters.len()).filter(|&i| engine_sourced(&counters[i]) == from_engine).collect();
            let mut group: Vec<Counter> = index.iter().map(|&i| counters[i].clone()).collect();
            if from_engine {
                drop_cache_repeats(&mut self.seen, &mut group, at.saturating_duration_since(self.started).as_secs_f64());
            }
            let dt = prev_at.map(|prev| at.saturating_duration_since(prev).as_secs_f64()).unwrap_or(0.0);
            for (&i, session) in index.iter().zip(baseline.rates(dt, &group)) {
                sessions[i] = Some(session);
            }
            baseline.commit(dt, &group);
            *prev_at = Some(at);
        }
        for (upstream, session) in router.upstreams.iter_mut().zip(sessions) {
            let mut session = session.unwrap_or_default();
            // The rows show the upstream's address; the full URL is only its history key.
            session.endpoint = upstream.session.endpoint.clone();
            // MIN/MAX need a fresh reading every sample to judge a busy 5 s window; through the
            // router's cached copy they would catch refresh steps and stale ramp-up gauges. The
            // station tabs read each engine directly and keep theirs.
            session.output_min_tps = None;
            session.output_max_tps = None;
            if upstream.state == UpstreamState::Down {
                // Not serving: no live rate, neither held across a gap nor the router's cached one.
                session.prompt_tps = None;
                session.output_tps = None;
            }
            upstream.session = session;
        }
        Ok(router)
    }
}

/// Whether a counter came from engine metrics (or is a gap in them) rather than from the router's
/// own per-upstream counters, which carry no engine name.
fn engine_sourced(counter: &Counter) -> bool {
    counter.harness != "—"
}

/// Turn a repeated copy of an upstream's counters into a missed scrape (see CACHE_REPEAT_SECS).
fn drop_cache_repeats(seen: &mut HashMap<String, ([Option<u64>; 5], f64)>, counters: &mut [Counter], now: f64) {
    for c in counters.iter_mut() {
        if c.prompt_total.is_none() && c.generated_total.is_none() {
            continue;
        }
        let values = [c.prompt_total, c.generated_total, c.active, c.queued, c.native_tps].map(|v| v.map(f64::to_bits));
        match seen.get(&c.endpoint) {
            Some((last, changed)) if *last == values && now - changed < CACHE_REPEAT_SECS => {
                c.prompt_total = None;
                c.generated_total = None;
            }
            Some((last, _)) if *last == values => {}
            _ => {
                seen.insert(c.endpoint.clone(), (values, now));
            }
        }
    }
    let live: HashSet<&str> = counters.iter().map(|c| c.endpoint.as_str()).collect();
    seen.retain(|endpoint, _| live.contains(endpoint.as_str()));
}

fn read_key(path: &str) -> Result<String, String> {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
        .map_err(|e| format!("key file {path}: {e}"))?;
    if !file.metadata().map_err(|e| format!("key file {path}: {e}"))?.is_file() {
        return Err(format!("key file {path}: not a regular file"));
    }
    let mut head = Vec::new();
    file.take(8192).read_to_end(&mut head).map_err(|e| format!("key file {path}: {e}"))?;
    String::from_utf8(head)
        .ok()
        .as_deref()
        .and_then(inference::api_key_line)
        .ok_or_else(|| format!("key file {path}: no usable key on its first line"))
}

/// One GET through curl. The body comes back only on a 2xx; the status is appended by
/// `--write-out` so an auth failure reads as one instead of as unparsable JSON. Redirects are not
/// followed, so the key can never be forwarded to another host. `--disable` (which must come
/// first) keeps a `~/.curlrc` from adding options such as a trace that would log the header.
fn fetch(url: &str, key: Option<&str>, accept: &str) -> Result<String, String> {
    fetch_via("curl", url, key, accept)
}

fn fetch_via(curl: &str, url: &str, key: Option<&str>, accept: &str) -> Result<String, String> {
    let mut args: Vec<String> = [
        "--disable", "--globoff", "--silent", "--show-error", "--proto", "=http,https", "--max-redirs", "0",
        "--max-time", &FETCH_TIMEOUT_SECS.to_string(), "--max-filesize", &MAX_BYTES.to_string(),
        "--header", &format!("Accept: {accept}"), "--write-out", "\n%{http_code}",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let stdin = key.map(|key| format!("Authorization: Bearer {key}\n"));
    if stdin.is_some() {
        args.extend(["--header".to_string(), "@-".to_string()]);
        // Over plain HTTP a forward proxy would read the header; through HTTPS it only tunnels.
        if url.starts_with("http://") {
            args.extend(["--noproxy".to_string(), "*".to_string()]);
        }
    }
    args.push(url.to_string());
    let (status, out, err) = run_bounded(
        curl,
        &args,
        stdin.as_deref().map(str::as_bytes),
        Duration::from_secs(FETCH_TIMEOUT_SECS + 2),
    )?;
    let text = String::from_utf8_lossy(&out);
    let (body, code) = text.rsplit_once('\n').unwrap_or(("", text.as_ref()));
    let code = code.trim();
    if code == "401" || code == "403" {
        return Err(format!("authentication failed (HTTP {code}): check the key file"));
    }
    // A transfer curl gave up on (timeout, --max-filesize) can still report a 200 status.
    if status != Some(0) {
        let why = String::from_utf8_lossy(&err);
        let why = why.lines().next().unwrap_or("").trim_start_matches("curl: ");
        return Err(if why.is_empty() { format!("curl exited {status:?}") } else { why.chars().take(120).collect() });
    }
    if !code.starts_with('2') {
        return Err(format!("HTTP {code}"));
    }
    if body.len() > MAX_BYTES {
        return Err("response too large".to_string());
    }
    Ok(body.to_string())
}

/// A URL from the router for a note: no userinfo, query or fragment, shortened.
fn safe_url(url: &str) -> String {
    let (scheme, rest) = url.split_once("://").map(|(s, r)| (Some(s), r)).unwrap_or((None, url));
    let rest = rest.split(['?', '#']).next().unwrap_or("");
    let (authority, path) = rest.split_once('/').map(|(a, p)| (a, format!("/{p}"))).unwrap_or((rest, String::new()));
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let shown = match scheme {
        Some(scheme) => format!("{scheme}://{authority}{path}"),
        None => format!("{authority}{path}"),
    };
    shown.chars().filter(|c| !c.is_control()).take(60).collect()
}

/// host:port of a URL, without any userinfo: the router's `spark_upstream` label, and what a row shows.
fn host_port(url: &str) -> &str {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    authority.rsplit('@').next().unwrap_or(authority)
}

fn host_of(authority: &str) -> String {
    if let Some(v6) = authority.strip_prefix('[') {
        return v6.split(']').next().unwrap_or(v6).to_string();
    }
    authority.rsplit_once(':').map(|(h, _)| h).unwrap_or(authority).to_string()
}

fn number(value: &Value) -> Option<f64> {
    value.as_f64().filter(|v| v.is_finite() && *v >= 0.0)
}

/// Turn the three responses into the router view and one counter per upstream (same order).
fn build(
    spec: &LlmSpec,
    engines: &mut HashMap<String, &'static str>,
    telemetry: &str,
    metrics: Option<&str>,
    catalog: Option<&str>,
) -> Result<(LlmRouter, Vec<Counter>), String> {
    let tel: Value = serde_json::from_str(telemetry).map_err(|e| format!("telemetry is not JSON: {e}"))?;
    let upstreams = tel
        .get("upstreams")
        .and_then(Value::as_object)
        .filter(|u| !u.is_empty())
        .ok_or("router reports no upstreams")?;
    if upstreams.len() > MAX_UPSTREAMS {
        return Err(format!("router reports {} upstreams; ccc shows at most {MAX_UPSTREAMS}", upstreams.len()));
    }
    let mut notes = Vec::new();
    let by_upstream: HashMap<String, Metrics> =
        metrics.map(|text| inference::parse_metrics_by(text, "spark_upstream")).unwrap_or_default();
    if metrics.is_some_and(|text| by_upstream.is_empty() && text.trim_start().starts_with('<')) {
        notes.push("metrics: not Prometheus text".to_string());
    }
    let catalog: Option<Value> = catalog.and_then(|text| {
        let parsed = serde_json::from_str::<Value>(text).ok().filter(Value::is_object);
        if parsed.is_none() {
            notes.push("models: not a JSON object".to_string());
        }
        parsed
    });
    // spark-shim labels engine metrics by host:port, so upstreams sharing one (paths behind a
    // reverse proxy) cannot be told apart there: they keep the router's own counters.
    let mut per_authority: HashMap<&str, usize> = HashMap::new();
    for url in upstreams.keys() {
        *per_authority.entry(host_port(url)).or_default() += 1;
    }
    let active_models: Option<Vec<String>> = catalog.as_ref().and_then(|c| c.get("data")?.as_array()).map(|models| {
        models
            .iter()
            .filter(|m| m.get("active").and_then(Value::as_bool) == Some(true))
            .filter_map(|m| m.get("id")?.as_str().map(str::to_string))
            .collect()
    });

    let mut rows: Vec<(LlmUpstream, Counter)> = Vec::new();
    for (url, item) in upstreams {
        // A malformed entry is reported, never shown as a healthy-looking row.
        if !item.is_object() {
            notes.push(format!("upstream {}: not an object", safe_url(url)));
            continue;
        }
        let Some(healthy) = item.get("healthy").and_then(Value::as_bool) else {
            notes.push(format!("upstream {}: no health flag", safe_url(url)));
            continue;
        };
        let endpoint = host_port(url).to_string();
        let shared = per_authority.get(endpoint.as_str()).copied().unwrap_or(0) > 1;
        let node = item
            .get("node")
            .and_then(Value::as_str)
            .filter(|n| !n.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| host_of(&endpoint));
        let node_label = spec
            .stations
            .iter()
            .find(|(address, _)| *address == node || *address == host_of(&endpoint))
            .map(|(_, label)| label.clone());
        let models: Vec<String> = item
            .get("models")
            .and_then(Value::as_array)
            .map(|m| m.iter().filter_map(Value::as_str).filter_map(inference::tidy_model).collect())
            .unwrap_or_default();
        let inflight = item.get("inflight").and_then(number);
        let waiting = item.get("waiting").and_then(number);
        let requests = item.get("requests").and_then(number).unwrap_or(0.0);
        let engine = by_upstream.get(&endpoint).filter(|m| m.family.is_some() && !shared);
        if let Some(family) = engine.and_then(|m| m.family) {
            engines.insert(url.clone(), family);
        }
        let known_engine = if shared { None } else { engines.get(url).copied() };
        let state = if healthy {
            UpstreamState::Serving
        } else {
            let had_traffic = requests > 0.0 || inflight.is_some_and(|n| n > 0.0) || engine.is_some();
            let serves_active = match &active_models {
                Some(active) => models.is_empty() || models.iter().any(|m| active.contains(m)),
                None => true,
            };
            if had_traffic && serves_active { UpstreamState::Down } else { UpstreamState::Standby }
        };
        let model = if models.is_empty() {
            engine.filter(|m| !m.models.is_empty()).map(|m| m.models.join(", "))
        } else {
            Some(models.join(", "))
        };
        // The full URL keys the rate history, stable whether or not a sibling shares the address.
        let mut counter = Counter { endpoint: url.clone(), model: model.clone(), ..Counter::default() };
        match (engine, known_engine) {
            (Some(m), _) => {
                counter.harness = m.family.unwrap_or("—").to_string();
                counter.active = m.active.or(inflight);
                counter.queued = m.queued.or(waiting);
                counter.prompt_total = m.prompt_total;
                counter.generated_total = m.generated_total;
                // A DOWN upstream's gauge is the router's last cached copy, not a live rate.
                counter.native_tps = m.native_tps.filter(|_| state != UpstreamState::Down);
            }
            // Seen before but missing now: a gap, so the windows hold briefly instead of resetting.
            (None, Some(family)) => {
                counter.harness = family.to_string();
                counter.active = inflight;
                counter.queued = waiting;
            }
            // No engine metrics ever: the router's own per-upstream counters (they move when a
            // request finishes, so their 5 s rate is lumpy, but zero stays a true zero).
            (None, None) => {
                counter.harness = "—".to_string();
                counter.active = inflight;
                counter.queued = waiting;
                counter.prompt_total = item.get("prompt_tokens").and_then(number);
                counter.generated_total = item.get("completion_tokens").and_then(number);
            }
        }
        let upstream = LlmUpstream {
            url: url.clone(),
            node,
            node_label,
            models,
            state,
            conversations: item.get("active_conversations").and_then(number),
            // Placeholder until sample() fills it from the rolling windows.
            session: crate::snapshot::InferenceSession {
                harness: counter.harness.clone(),
                endpoint,
                model,
                ..Default::default()
            },
        };
        rows.push((upstream, counter));
    }
    let rank = |s: UpstreamState| match s {
        UpstreamState::Down => 0,
        UpstreamState::Serving => 1,
        UpstreamState::Standby => 2,
    };
    rows.sort_by(|(a, _), (b, _)| {
        rank(a.state)
            .cmp(&rank(b.state))
            .then_with(|| a.node_label.as_deref().unwrap_or(&a.node).cmp(b.node_label.as_deref().unwrap_or(&b.node)))
            .then_with(|| a.url.cmp(&b.url))
    });
    if rows.is_empty() {
        return Err(format!("router reports no usable upstreams ({})", notes.join("; ")));
    }
    if per_authority.values().any(|&n| n > 1) {
        notes.push("some upstreams share a host:port; they show the router's own counters".to_string());
    }
    let live: HashSet<&str> = rows.iter().map(|(u, _)| u.url.as_str()).collect();
    engines.retain(|url, _| live.contains(url.as_str()));

    let mut routing: Vec<(String, u64)> = tel
        .get("routing")
        .and_then(Value::as_object)
        .map(|r| r.iter().filter_map(|(k, v)| Some((k.clone(), v.as_u64()?))).collect())
        .unwrap_or_default();
    routing.sort();
    let router = LlmRouter {
        url: spec.url.clone(),
        conversations: tel.get("active_conversations").and_then(number),
        routing,
        default_model: catalog
            .as_ref()
            .and_then(|c| c.get("default_model")?.as_str().and_then(inference::tidy_model)),
        upstreams: rows.iter().map(|(u, _)| u.clone()).collect(),
        notes,
    };
    Ok((router, rows.into_iter().map(|(_, c)| c).collect()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TELEMETRY: &str = r#"{
        "active_conversations": 68,
        "active_conversations_by_model": {"swift": 46, "qwen4-35b-a3b": 22},
        "routing": {"new": 1908, "slot_wait": 26, "sticky": 1096},
        "upstreams": {
            "http://198.51.100.4:8050": {"healthy": false, "inflight": 0, "waiting": null, "node": "192.0.2.4",
                "active_conversations": 0, "models": ["swift-uncensored"], "requests": 0,
                "prompt_tokens": 0, "completion_tokens": 0},
            "http://198.51.100.4:8060": {"healthy": true, "inflight": 1, "waiting": null, "node": "192.0.2.4",
                "active_conversations": 22, "models": ["qwen4-35b-a3b"], "requests": 991,
                "prompt_tokens": 176146192, "completion_tokens": 1607562},
            "http://127.0.0.1:8070": {"healthy": true, "inflight": 0, "waiting": 0, "node": "192.0.2.3",
                "active_conversations": 46, "models": ["swift"], "requests": 238,
                "prompt_tokens": 14272862, "completion_tokens": 142789},
            "http://127.0.0.1:8090": {"healthy": false, "inflight": 0, "node": "192.0.2.3",
                "models": ["swift"], "requests": 12, "prompt_tokens": 5, "completion_tokens": 9}
        }
    }"#;

    const CATALOG: &str = r#"{"default_model": "swift", "data": [
        {"id": "swift", "active": true}, {"id": "swift-uncensored", "active": false},
        {"id": "qwen4-35b-a3b", "active": true}]}"#;

    fn metrics(basalt_generated: u64, vllm_generated: u64) -> String {
        format!(
            "# HELP spark_shim_upstream_inflight x\n\
             spark_shim_upstream_inflight{{spark_upstream=\"198.51.100.4:8060\"}} 1\n\
             basalt_generation_tokens_total{{model_name=\"qwen4-35b-a3b\",spark_upstream=\"198.51.100.4:8060\"}} {basalt_generated}\n\
             basalt_prompt_tokens_total{{model_name=\"qwen4-35b-a3b\",spark_upstream=\"198.51.100.4:8060\"}} 5000\n\
             basalt_requests_running{{model_name=\"qwen4-35b-a3b\",spark_upstream=\"198.51.100.4:8060\"}} 1\n\
             basalt_requests_waiting{{model_name=\"qwen4-35b-a3b\",spark_upstream=\"198.51.100.4:8060\"}} 0\n\
             basalt_decode_tokens_per_second{{model_name=\"qwen4-35b-a3b\",spark_upstream=\"198.51.100.4:8060\"}} 41.5\n\
             vllm:generation_tokens_total{{engine=\"0\",model_name=\"swift-1m\",spark_upstream=\"127.0.0.1:8070\"}} {vllm_generated}\n\
             vllm:num_requests_running{{engine=\"0\",model_name=\"swift-1m\",spark_upstream=\"127.0.0.1:8070\"}} 0.0\n"
        )
    }

    fn spec() -> LlmSpec {
        LlmSpec {
            label: "spark".into(),
            url: "https://llm.example".into(),
            key_file: None,
            stations: vec![("192.0.2.3".into(), "DGX1".into()), ("192.0.2.4".into(), "DGX2".into())],
        }
    }

    #[test]
    fn upstreams_map_to_station_nodes_models_and_states() {
        let mut engines = HashMap::new();
        let (router, counters) =
            build(&spec(), &mut engines, TELEMETRY, Some(&metrics(1000, 2000)), Some(CATALOG)).unwrap();
        assert_eq!(router.conversations, Some(68.0));
        assert_eq!(router.default_model.as_deref(), Some("swift"));
        assert_eq!(router.routing[0], ("new".to_string(), 1908));
        let rows: Vec<_> = router
            .upstreams
            .iter()
            .map(|u| (u.state, u.node_label.as_deref().unwrap_or("?"), u.session.endpoint.as_str(), u.session.harness.as_str()))
            .collect();
        assert_eq!(
            rows,
            [
                // served traffic, now unhealthy, and its model is active: DOWN sorts first
                (UpstreamState::Down, "DGX1", "127.0.0.1:8090", "—"),
                (UpstreamState::Serving, "DGX1", "127.0.0.1:8070", "vLLM"),
                (UpstreamState::Serving, "DGX2", "198.51.100.4:8060", "Basalt"),
                // never served, its model is on standby: a resting replica, not an outage
                (UpstreamState::Standby, "DGX2", "198.51.100.4:8050", "—"),
            ]
        );
        let basalt = router.upstreams.iter().position(|u| u.session.harness == "Basalt").unwrap();
        assert_eq!(router.upstreams[basalt].conversations, Some(22.0));
        assert_eq!(router.upstreams[basalt].models, ["qwen4-35b-a3b"]);
        // the engine's own counters, not the router's request-end totals
        assert_eq!(counters[basalt].generated_total, Some(1000.0));
        assert_eq!(counters[basalt].active, Some(1.0));
        assert_eq!(counters[basalt].native_tps, Some(41.5));
        // the router's model id wins over the engine's served name on this tab
        assert_eq!(counters[1].model.as_deref(), Some("swift"));
        // an upstream with no engine metrics falls back to the router's counters
        assert_eq!(counters[3].generated_total, Some(0.0));
    }

    #[test]
    fn rates_come_from_engine_counters_and_survive_a_missed_metrics_scrape() {
        let mut engines = HashMap::new();
        let mut baseline = Baseline::new();
        let (_, first) = build(&spec(), &mut engines, TELEMETRY, Some(&metrics(1000, 2000)), None).unwrap();
        baseline.commit(0.0, &first);
        let (_, second) = build(&spec(), &mut engines, TELEMETRY, Some(&metrics(1100, 2400)), None).unwrap();
        let rates = baseline.rates(2.0, &second);
        let row = |harness: &str| rates.iter().find(|r| r.harness == harness).unwrap().clone();
        // Basalt's counters settle at request end, so its 5 s column is its live gauge while the
        // 1-minute window still averages the counters; vLLM's counters move live.
        assert_eq!((row("Basalt").output_tps, row("Basalt").output_1m_tps), (Some(41.5), Some(50.0)));
        assert_eq!(row("vLLM").output_tps, Some(200.0));
        baseline.commit(2.0, &second);
        // /metrics fails once: the engines keep their harness (same window key) and hold the rate
        let (_, gap) = build(&spec(), &mut engines, TELEMETRY, None, None).unwrap();
        assert!(gap.iter().any(|c| c.harness == "Basalt" && c.generated_total.is_none()));
        let held = baseline.rates(1.0, &gap);
        assert_eq!(held.iter().find(|r| r.harness == "vLLM").unwrap().output_tps, Some(200.0));
        assert_eq!(held.iter().find(|r| r.harness == "Basalt").unwrap().output_tps, Some(41.5));
        // without the catalog an unhealthy upstream that served traffic is still DOWN
        let (router, _) = build(&spec(), &mut engines, TELEMETRY, None, None).unwrap();
        assert_eq!(router.upstreams.iter().filter(|u| u.state == UpstreamState::Down).count(), 1);
    }

    #[test]
    fn cached_metric_copies_do_not_make_the_five_second_rate_swing() {
        // vLLM decodes a steady 60 tok/s; the router refreshes its copy every 3 s; ccc polls each second.
        let mut seen = HashMap::new();
        let mut baseline = Baseline::new();
        let counter = |generated: f64| Counter {
            harness: "vLLM".into(), endpoint: "127.0.0.1:8070".into(), active: Some(1.0),
            prompt_total: Some(0.0), generated_total: Some(generated), ..Counter::default()
        };
        let mut rates = Vec::new();
        for second in 0..30 {
            let copy = (second / 3 * 3) as f64 * 60.0;
            let mut counters = vec![counter(copy)];
            drop_cache_repeats(&mut seen, &mut counters, second as f64);
            let dt = if second == 0 { 0.0 } else { 1.0 };
            if second >= 9 {
                rates.push(baseline.rates(dt, &counters)[0].output_tps.unwrap());
            }
            baseline.commit(dt, &counters);
        }
        assert!(rates.iter().all(|r| (r - 60.0).abs() < 0.01), "steady 60 tok/s must read 60: {rates:?}");

        // once the copy stops changing for longer than a refresh, the engine is idle and reads 0
        let mut idle = Vec::new();
        for second in 30..45 {
            let mut counters = vec![counter(27.0 * 60.0)];
            drop_cache_repeats(&mut seen, &mut counters, second as f64);
            idle.push(baseline.rates(1.0, &counters)[0].output_tps);
            baseline.commit(1.0, &counters);
        }
        assert_eq!(idle.last().copied().flatten(), Some(0.0), "{idle:?}");
    }

    #[test]
    fn bad_responses_are_errors_not_empty_routers() {
        let mut engines = HashMap::new();
        assert!(build(&spec(), &mut engines, "<html>", None, None).unwrap_err().contains("not JSON"));
        assert!(build(&spec(), &mut engines, r#"{"upstreams": {}}"#, None, None).unwrap_err().contains("no upstreams"));
    }

    #[test]
    fn urls_and_station_addresses() {
        assert_eq!(normalize_url("https://llm.example/").unwrap(), "https://llm.example");
        assert_eq!(normalize_url("http://192.0.2.3:8080").unwrap(), "http://192.0.2.3:8080");
        assert!(normalize_url("ftp://llm.example").is_err());
        assert!(normalize_url("https://user:pw@llm.example").is_err());
        assert!(!normalize_url("ftp://user:hunter2@llm.example").unwrap_err().contains("hunter2"), "errors never echo the URL");
        assert!(normalize_url("https://").is_err());
        assert!(normalize_url("https://llm.example/?k=1").is_err());
        assert_eq!(station_address("jessedye@192.0.2.4"), "192.0.2.4");
        assert_eq!(station_address("[2001:db8::1]"), "2001:db8::1");
        assert_eq!(host_of("[2001:db8::1]:8080"), "2001:db8::1");
        assert_eq!(host_port("http://198.51.100.4:8060/v1"), "198.51.100.4:8060");
    }

    #[test]
    fn malformed_upstreams_are_reported_not_shown_as_rows() {
        let mut engines = HashMap::new();
        let tel = r#"{"upstreams": {"http://192.0.2.9:8060": null, "http://192.0.2.9:8070": {"inflight": 0},
            "http://127.0.0.1:8070": {"healthy": true, "models": ["swift"]}}}"#;
        let (router, counters) = build(&spec(), &mut engines, tel, Some("<html>oops</html>"), Some("<html>")).unwrap();
        assert_eq!((router.upstreams.len(), counters.len()), (1, 1));
        let notes = router.notes.join("\n");
        assert!(notes.contains("192.0.2.9:8060: not an object"), "{notes}");
        assert!(notes.contains("192.0.2.9:8070: no health flag"), "{notes}");
        assert!(notes.contains("metrics: not Prometheus text") && notes.contains("models: not a JSON object"), "{notes}");
        let secret = r#"{"upstreams": {"http://user:pw@192.0.2.9:8060/x?k=v": null, "http://127.0.0.1:8070": {"healthy": true}}}"#;
        let (router, _) = build(&spec(), &mut engines, secret, None, None).unwrap();
        let notes = router.notes.join("\n");
        assert!(notes.contains("http://192.0.2.9:8060/x: not an object") && !notes.contains("pw") && !notes.contains("k=v"), "{notes}");
        assert_eq!(host_port("http://user:pw@192.0.2.9:8060/x"), "192.0.2.9:8060");
        let only_bad = r#"{"upstreams": {"http://192.0.2.9:8060": null}}"#;
        assert!(build(&spec(), &mut engines, only_bad, None, None).unwrap_err().contains("no usable upstreams"));
        let many: Vec<String> = (0..300).map(|i| format!("\"http://192.0.2.1:{}\": {{\"healthy\": true}}", 1000 + i)).collect();
        let huge = format!("{{\"upstreams\": {{{}}}}}", many.join(","));
        assert!(build(&spec(), &mut engines, &huge, None, None).unwrap_err().contains("at most 256"));
    }

    #[test]
    fn upstreams_sharing_a_host_port_keep_separate_histories_and_router_counters() {
        let mut engines = HashMap::new();
        let tel = r#"{"upstreams": {
            "http://192.0.2.5:8000/a": {"healthy": true, "models": ["a"], "requests": 1, "completion_tokens": 10},
            "http://192.0.2.5:8000/b": {"healthy": true, "models": ["b"], "requests": 1, "completion_tokens": 20}}}"#;
        let engine = "vllm:generation_tokens_total{spark_upstream=\"192.0.2.5:8000\"} 999\n";
        let (router, counters) = build(&spec(), &mut engines, tel, Some(engine), None).unwrap();
        let keys: Vec<&str> = counters.iter().map(|c| c.endpoint.as_str()).collect();
        assert_eq!(keys, ["http://192.0.2.5:8000/a", "http://192.0.2.5:8000/b"]);
        let generated: Vec<Option<f64>> = counters.iter().map(|c| c.generated_total).collect();
        assert_eq!(generated, [Some(10.0), Some(20.0)], "not the ambiguous engine counter twice");
        assert!(router.notes.iter().any(|n| n.contains("share a host:port")));
    }

    #[test]
    fn a_new_route_on_the_same_address_does_not_inherit_the_old_engine() {
        let mut engines = HashMap::new();
        let old = r#"{"upstreams": {"http://192.0.2.5:8000/old": {"healthy": true, "requests": 1}}}"#;
        let engine = "vllm:generation_tokens_total{spark_upstream=\"192.0.2.5:8000\"} 999\n";
        build(&spec(), &mut engines, old, Some(engine), None).unwrap();
        let new = r#"{"upstreams": {"http://192.0.2.5:8000/new": {"healthy": true, "requests": 1, "completion_tokens": 50}}}"#;
        let (_, counters) = build(&spec(), &mut engines, new, None, None).unwrap();
        assert_eq!((counters[0].harness.as_str(), counters[0].generated_total), ("—", Some(50.0)), "not a gap in /old's engine");
    }

    #[test]
    fn a_down_upstream_contributes_no_cached_live_rate() {
        let mut engines = HashMap::new();
        let tel = r#"{"upstreams": {"http://198.51.100.4:8060":
            {"healthy": false, "requests": 5, "models": ["qwen4-35b-a3b"]}}}"#;
        let (router, counters) = build(&spec(), &mut engines, tel, Some(&metrics(10, 0)), Some(CATALOG)).unwrap();
        assert!(router.upstreams[0].state == UpstreamState::Down);
        assert_eq!(counters[0].native_tps, None, "the router's cached 41.5 is not live");
        assert_eq!(counters[0].generated_total, Some(10.0));
    }

    #[test]
    fn the_key_reaches_curl_on_stdin_only() {
        use std::os::unix::fs::PermissionsExt;
        // A fake curl that records its argv and stdin, so the test can prove where the key went.
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let fake = dir.path().join("curl");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{0}.args'\ncat > '{0}.stdin'\nprintf '{{}}\\n200'\n",
            log.display()
        );
        std::fs::write(&fake, script).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let curl = fake.display().to_string();
        // A test thread forking in parallel can briefly inherit the script's write fd, so exec
        // fails with ETXTBSY (os error 26) for a moment after writing it. Retry that one error.
        let mut body = Err(String::new());
        for _ in 0..50 {
            body = fetch_via(&curl, "https://llm.example/v1/spark/telemetry", Some("s3cret-key"), "application/json");
            match &body {
                Err(e) if e.contains("os error 26") => std::thread::sleep(std::time::Duration::from_millis(20)),
                _ => break,
            }
        }
        assert_eq!(body.unwrap(), "{}");
        let args = std::fs::read_to_string(dir.path().join("log.args")).unwrap();
        let stdin = std::fs::read_to_string(dir.path().join("log.stdin")).unwrap();
        assert!(!args.contains("s3cret-key"), "key leaked onto curl's command line: {args}");
        assert!(args.contains("@-") && args.contains("--max-redirs"), "{args}");
        assert_eq!(args.lines().next(), Some("--disable"), "~/.curlrc is ignored only when --disable comes first");
        assert_eq!(stdin, "Authorization: Bearer s3cret-key\n");
        assert!(!args.contains("--noproxy"), "through HTTPS a proxy only tunnels: {args}");
        // over plain HTTP a keyed request bypasses any proxy, which would read the header
        fetch_via(&curl, "http://llm.example/v1/spark/telemetry", Some("s3cret-key"), "application/json").unwrap();
        let args = std::fs::read_to_string(dir.path().join("log.args")).unwrap();
        assert!(args.contains("--noproxy\n*\n") && !args.contains("s3cret-key"), "{args}");
    }
}
