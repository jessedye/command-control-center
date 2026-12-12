//! Discovery and listener-wide token rates for local AI inference servers.

use crate::snapshot::InferenceSession;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::time::{Duration, Instant};

const MAX_METRICS_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub struct Process {
    pub pid: u32,
    pub args: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Counter {
    pub harness: String,
    pub endpoint: String,
    pub connect_host: String,
    pub pid: u32,
    /// Served model name(s): the metrics' `model_name` label, else the command line's.
    pub model: Option<String>,
    /// `--api-key-file` of a server whose /metrics needs its key (Basalt). Local scrapes only: the
    /// key is read at scrape time, sent to that listener alone, and never kept or framed.
    pub api_key_file: Option<String>,
    pub active: Option<f64>,
    pub queued: Option<f64>,
    pub prompt_total: Option<f64>,
    pub generated_total: Option<f64>,
    /// The server's own live output tok/s gauge, when it exports one.
    pub native_tps: Option<f64>,
}

/// Harnesses whose token counters move only when a request finishes: Basalt writes its totals at
/// request end, so a 5 s window over them reads zero during generation and spikes afterwards. OUT 5S
/// takes their live decode gauge (summed over parallel requests) instead. They export no live input
/// rate (Basalt's prefill gauge is the last request's prefill speed, held while any request runs),
/// so IN 5S stays empty. The 1/5/15-minute and since-start figures still come from the counters,
/// which are right over those spans.
fn counters_settle_at_request_end(harness: &str) -> bool {
    harness == "Basalt"
}

#[derive(Debug, Clone, Copy)]
struct Harness {
    name: &'static str,
    default_port: u16,
}

#[derive(Default, Debug, Clone)]
pub(crate) struct Metrics {
    pub active: Option<f64>,
    pub queued: Option<f64>,
    pub prompt_total: Option<f64>,
    pub generated_total: Option<f64>,
    pub native_tps: Option<f64>,
    /// Distinct `model_name` labels on the token and request metrics, in first-seen order.
    pub models: Vec<String>,
    /// Harness whose metric names were seen (`vllm:*` is vLLM, `basalt_*` is Basalt, …).
    pub family: Option<&'static str>,
}

const RATE_WINDOW_SECS: f64 = 5.0;
/// Longer averaging windows for output tokens/sec: 1, 5 and 15 minutes.
const LONG_WINDOWS_SECS: [f64; 3] = [60.0, 300.0, 900.0];
/// Input tokens/sec also gets a 5-minute average; prefill is too bursty to read from 5 s alone.
const PROMPT_LONG_WINDOW_SECS: f64 = 300.0;
const LONG_HISTORY_SECS: f64 = 900.0;

#[derive(Clone, Copy)]
struct CounterPoint {
    dt: f64,
    prompt: Option<f64>,
    generated: Option<f64>,
}

#[derive(Clone, Copy)]
struct LongPoint {
    t: f64,
    prompt: Option<f64>,
    generated: Option<f64>,
}

/// MIN/MAX only trust an interval this short: a longer one (an SSH outage, a slow scrape) could hide
/// idle time inside what looks like one busy stretch. Covers sample intervals up to 10 s.
const MAX_BUSY_GAP_SECS: f64 = 2.0 * RATE_WINDOW_SECS;

/// Per-listener history since this viewer started watching it.
#[derive(Default)]
struct LongTerm {
    points: VecDeque<LongPoint>,
    clock: f64,
    /// Last value seen for each counter and when, so a restart is caught even across a gap in which
    /// that counter was missing, and the gap's seconds still count toward the lifetime average.
    last_prompt: Option<f64>,
    last_generated: Option<(f64, f64)>,
    life_generated: f64,
    life_secs: f64,
    /// Seconds the listener has been continuously busy, so MIN/MAX only see 5 s windows that lie
    /// entirely inside a busy stretch; a window straddling idle time would read low and pin the
    /// minimum near zero, which says nothing about generation speed.
    busy: bool,
    busy_secs: f64,
    out_min: Option<f64>,
    out_max: Option<f64>,
}

impl LongTerm {
    fn reset_by(&self, c: &Counter) -> bool {
        c.prompt_total.zip(self.last_prompt).is_some_and(|(now, old)| now < old)
            || c.generated_total.zip(self.last_generated).is_some_and(|(now, (_, old))| now < old)
    }

    /// Busy now: requests running, or, for a harness without that gauge, tokens produced in the
    /// latest interval (a trailing 5 s rate would stay above zero for 5 s after generation stops).
    fn busy_now(&self, c: &Counter) -> bool {
        match c.active {
            Some(active) => active > 0.0,
            None => c.generated_total.zip(self.last_generated).is_some_and(|(now, (_, old))| now > old),
        }
    }

    /// Output tokens and seconds since the last generated sample; after a restart the counter
    /// started again from zero, so its whole value is new tokens.
    fn generated_delta(&self, c: &Counter, now_t: f64) -> Option<(f64, f64)> {
        let now = c.generated_total?;
        let (t, old) = self.last_generated?;
        Some((if now >= old { now - old } else { now }, (now_t - t).max(0.0)))
    }
}

#[derive(Clone, Copy, Default)]
struct LongRates {
    prompt_5m: Option<f64>,
    output: [Option<f64>; 3],
    average: Option<f64>,
    minimum: Option<f64>,
    maximum: Option<f64>,
}

#[derive(Default)]
pub struct Baseline {
    history: HashMap<String, VecDeque<CounterPoint>>,
    missed_dt: HashMap<String, f64>,
    last_rates: HashMap<String, (Option<f64>, Option<f64>)>,
    long: HashMap<String, LongTerm>,
    last_long: HashMap<String, LongRates>,
}

impl Baseline {
    pub fn new() -> Self {
        Self::default()
    }

    fn window_rate(
        &self,
        key: &str,
        dt: f64,
        current: Option<f64>,
        select: fn(&CounterPoint) -> Option<f64>,
    ) -> Option<f64> {
        let now = current?;
        let history = self.history.get(key)?;
        let mut elapsed = dt + self.missed_dt.get(key).copied().unwrap_or(0.0);
        let mut oldest = None;
        for (index, point) in history.iter().enumerate().rev() {
            oldest = select(point);
            // A point's dt is the interval before it, so the oldest point's dt has no anchor
            // (after a history reset it would stretch the span and understate the rate).
            if elapsed >= RATE_WINDOW_SECS || index == 0 {
                break;
            }
            elapsed += point.dt.max(0.0);
        }
        let old = oldest?;
        (elapsed > 0.0 && now >= old).then_some((now - old) / elapsed)
    }

    /// Average over `window` seconds ending now; until that much history exists, over what there is.
    /// The walk back stops at a counter decrease, so a restart never pairs post- and pre-restart values.
    fn long_window(
        term: &LongTerm,
        now_t: f64,
        window: f64,
        current: Option<f64>,
        select: fn(&LongPoint) -> Option<f64>,
    ) -> Option<f64> {
        let now = current?;
        let mut newer = now;
        let mut chosen = None;
        for point in term.points.iter().rev() {
            if let Some(value) = select(point) {
                if value > newer {
                    break;
                }
                chosen = Some((point.t, value));
                newer = value;
                if now_t - point.t >= window {
                    break;
                }
            }
        }
        let (t, old) = chosen?;
        let span = now_t - t;
        (span > 0.0).then(|| (now - old) / span)
    }

    fn long_rates(&self, key: &str, dt_total: f64, c: &Counter, output_5s: Option<f64>) -> LongRates {
        let Some(term) = self.long.get(key) else {
            return LongRates::default();
        };
        let now_t = term.clock + dt_total;
        let reset = term.reset_by(c);
        let mut output = [None; 3];
        let mut prompt_5m = None;
        if !reset {
            for (slot, window) in output.iter_mut().zip(LONG_WINDOWS_SECS) {
                *slot = Self::long_window(term, now_t, window, c.generated_total, |p| p.generated);
            }
            prompt_5m = Self::long_window(term, now_t, PROMPT_LONG_WINDOW_SECS, c.prompt_total, |p| p.prompt);
        }
        let average = match term.generated_delta(c, now_t) {
            Some((tokens, secs)) if term.life_secs + secs > 0.0 => {
                Some((term.life_generated + tokens) / (term.life_secs + secs))
            }
            _ => self.last_long.get(key).and_then(|r| r.average),
        };
        let sample = (!reset
            && term.busy_now(c)
            && term.busy
            && dt_total <= MAX_BUSY_GAP_SECS
            && term.busy_secs + dt_total >= RATE_WINDOW_SECS)
            .then_some(output_5s)
            .flatten()
            .filter(|rate| *rate > 0.0);
        let minimum = match (term.out_min, sample) {
            (Some(old), Some(new)) => Some(old.min(new)),
            (old, new) => old.or(new),
        };
        let maximum = match (term.out_max, sample) {
            (Some(old), Some(new)) => Some(old.max(new)),
            (old, new) => old.or(new),
        };
        LongRates { prompt_5m, output, average, minimum, maximum }
    }

    pub fn rates(&self, dt_secs: f64, counters: &[Counter]) -> Vec<InferenceSession> {
        counters
            .iter()
            .map(|c| {
                let key = counter_key(c);
                let previous = self.last_rates.get(&key).copied().unwrap_or_default();
                let missed = self.missed_dt.get(&key).copied().unwrap_or(0.0) + dt_secs;
                let whole_scrape_missed = c.prompt_total.is_none() && c.generated_total.is_none();
                let reset = self.long.get(&key).is_some_and(|term| term.reset_by(c));
                let settles = counters_settle_at_request_end(&c.harness);
                let prompt = match c.prompt_total {
                    _ if settles => None,
                    Some(_) if reset => None,
                    Some(_) => self.window_rate(&key, dt_secs, c.prompt_total, |p| p.prompt),
                    None if whole_scrape_missed && missed <= RATE_WINDOW_SECS => previous.0,
                    None => None,
                };
                let output = match c.generated_total {
                    // Counters that move only at request end would read zero while decoding and
                    // spike at the finish: a scrape of such a harness shows its live gauge, or
                    // nothing. (A wholly missed scrape still holds the last rate, below.)
                    _ if settles && !whole_scrape_missed => c.native_tps,
                    Some(_) if reset => c.native_tps,
                    Some(_) => self.window_rate(&key, dt_secs, c.generated_total, |p| p.generated).or(c.native_tps),
                    // Hold the last rate across a briefly failed scrape only; a listener that stops
                    // exporting just this counter would otherwise show a stale rate forever.
                    None if whole_scrape_missed && missed <= RATE_WINDOW_SECS && c.native_tps.is_none() => previous.1,
                    None => c.native_tps,
                };
                let long = if !whole_scrape_missed {
                    self.long_rates(&key, missed, c, output)
                } else {
                    // A missed scrape keeps the long-run figures; the windowed ones only while still fresh.
                    let mut kept = self.last_long.get(&key).copied().unwrap_or_default();
                    if missed > RATE_WINDOW_SECS {
                        kept.prompt_5m = None;
                        kept.output = [None; 3];
                    }
                    kept
                };
                InferenceSession {
                    harness: c.harness.clone(),
                    endpoint: c.endpoint.clone(),
                    model: c.model.clone(),
                    pid: c.pid,
                    active: c.active,
                    queued: c.queued,
                    prompt_tps: prompt,
                    prompt_5m_tps: long.prompt_5m,
                    output_tps: output,
                    output_1m_tps: long.output[0],
                    output_5m_tps: long.output[1],
                    output_15m_tps: long.output[2],
                    output_avg_tps: long.average,
                    output_min_tps: long.minimum,
                    output_max_tps: long.maximum,
                }
            })
            .collect()
    }

    pub fn commit(&mut self, dt_secs: f64, counters: &[Counter]) {
        let rates = self.rates(dt_secs, counters);
        for (c, row) in counters.iter().zip(rates) {
            let key = counter_key(c);
            if c.prompt_total.is_none() && c.generated_total.is_none() {
                *self.missed_dt.entry(key.clone()).or_insert(0.0) += dt_secs.max(0.0);
                // Nothing is known about the missed time, so a busy stretch cannot span it.
                if let Some(term) = self.long.get_mut(&key) {
                    term.busy = false;
                    term.busy_secs = 0.0;
                }
                if c.native_tps.is_some() {
                    self.last_rates.entry(key).or_default().1 = row.output_tps;
                }
                continue;
            }
            let dt = dt_secs.max(0.0) + self.missed_dt.remove(&key).unwrap_or(0.0);
            let term = self.long.entry(key.clone()).or_default();
            let now_t = term.clock + dt;
            let history = self.history.entry(key.clone()).or_default();
            let reset = term.reset_by(c)
                || history.back().is_some_and(|previous| {
                    c.prompt_total.zip(previous.prompt).is_some_and(|(now, old)| now < old)
                        || c.generated_total.zip(previous.generated).is_some_and(|(now, old)| now < old)
                });
            if reset {
                history.clear();
                term.points.clear();
            }
            history.push_back(CounterPoint { dt, prompt: c.prompt_total, generated: c.generated_total });
            while history.len() > 1 {
                let total: f64 = history.iter().map(|point| point.dt.max(0.0)).sum();
                let oldest = history.front().map(|point| point.dt.max(0.0)).unwrap_or(0.0);
                if total - oldest < RATE_WINDOW_SECS {
                    break;
                }
                history.pop_front();
            }

            if let Some((tokens, secs)) = term.generated_delta(c, now_t) {
                term.life_generated += tokens;
                term.life_secs += secs;
            }
            let busy = !reset && term.busy_now(c);
            term.busy_secs = if busy && term.busy && dt <= MAX_BUSY_GAP_SECS { term.busy_secs + dt } else { 0.0 };
            term.busy = busy || (reset && c.active.is_some_and(|active| active > 0.0));
            term.clock = now_t;
            if let Some(prompt) = c.prompt_total {
                term.last_prompt = Some(prompt);
            }
            if let Some(generated) = c.generated_total {
                term.last_generated = Some((now_t, generated));
            }
            term.points.push_back(LongPoint { t: now_t, prompt: c.prompt_total, generated: c.generated_total });
            while term.points.len() > 1 && now_t - term.points[1].t >= LONG_HISTORY_SECS {
                term.points.pop_front();
            }
            term.out_min = row.output_min_tps;
            term.out_max = row.output_max_tps;
            self.last_long.insert(key.clone(), LongRates {
                prompt_5m: row.prompt_5m_tps,
                output: [row.output_1m_tps, row.output_5m_tps, row.output_15m_tps],
                average: row.output_avg_tps,
                minimum: row.output_min_tps,
                maximum: row.output_max_tps,
            });

            let previous = self.last_rates.entry(key).or_default();
            if c.prompt_total.is_some() {
                previous.0 = row.prompt_tps;
            }
            if c.generated_total.is_some() || c.native_tps.is_some() {
                previous.1 = row.output_tps;
            }
        }
        let live: HashSet<String> = counters.iter().map(counter_key).collect();
        self.history.retain(|key, _| live.contains(key));
        self.missed_dt.retain(|key, _| live.contains(key));
        self.last_rates.retain(|key, _| live.contains(key));
        self.long.retain(|key, _| live.contains(key));
        self.last_long.retain(|key, _| live.contains(key));
    }
}

fn counter_key(c: &Counter) -> String {
    format!("{}|{}", c.harness, c.endpoint)
}

pub fn discover(processes: &[Process]) -> Vec<Counter> {
    let mut found: Vec<Counter> = Vec::new();
    for process in processes {
        let Some(harness) = identify(&process.args) else { continue };
        let port = option_value(&process.args, &["--metrics-port", "--port", "--http-port"])
            .and_then(|v| v.parse::<u16>().ok())
            .unwrap_or(harness.default_port);
        let advertised = option_value(&process.args, &["--host", "--http-address", "--address"])
            .unwrap_or("127.0.0.1")
            .trim_matches(['[', ']']);
        let host = match advertised {
            "" | "0.0.0.0" | "::" | "*" => "127.0.0.1",
            "localhost" => "127.0.0.1",
            other => other,
        };
        if host.contains('/') || host.chars().any(char::is_whitespace) {
            continue;
        }
        let endpoint = if host.contains(':') {
            format!("[{host}]:{port}")
        } else {
            format!("{host}:{port}")
        };
        if found.iter().any(|c| c.harness == harness.name && c.endpoint == endpoint) {
            continue;
        }
        found.push(Counter {
            harness: harness.name.to_string(),
            endpoint,
            connect_host: host.to_string(),
            pid: process.pid,
            model: model_from_args(&process.args, harness.name),
            api_key_file: option_value(&process.args, &["--api-key-file"])
                .filter(|path| !path.is_empty())
                .map(str::to_string),
            ..Counter::default()
        });
    }
    found.sort_by(|a, b| a.endpoint.cmp(&b.endpoint).then(a.harness.cmp(&b.harness)));
    found
}

/// The model a server's command line names, for harnesses whose metrics carry no `model_name`
/// label (llama.cpp) and as the fallback when a scrape fails. An explicit served name wins over a
/// path; a path shortens to its file or folder name.
fn model_from_args(args: &[String], harness: &str) -> Option<String> {
    let after = |word: &str| {
        let at = args.iter().position(|a| a.rsplit('/').next() == Some(word))?;
        args.get(at + 1).filter(|next| !next.starts_with('-')).map(String::as_str)
    };
    let named = option_value(args, &["--served-model-name", "--alias", "--model-name"]);
    let raw = named.or_else(|| match harness {
        "vLLM" => after("serve").or_else(|| option_value(args, &["--model"])),
        "llama.cpp" => option_value(args, &["-m", "--model", "-hf", "--hf-repo"]),
        "SGLang" => option_value(args, &["--model-path", "--model"]),
        "TGI" => option_value(args, &["--model-id"]),
        "TensorRT-LLM" => after("trtllm-serve").or_else(|| option_value(args, &["--model"])),
        "LMDeploy" => after("api_server"),
        // python's own `-m` names a module, so only the long flag is a model here
        _ => option_value(args, &["--model"]),
    })?;
    tidy_model(raw)
}

/// A model name fit for a table cell: a filesystem path becomes its last component without a
/// weights extension; a hub id like `Qwen/Qwen3-8B` stays whole.
pub(crate) fn tidy_model(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let name = if raw.starts_with(['/', '.', '~']) {
        let base = raw.trim_end_matches('/').rsplit('/').next().unwrap_or(raw);
        [".gguf", ".basalt", ".safetensors", ".bin"]
            .iter()
            .find_map(|ext| base.strip_suffix(ext))
            .unwrap_or(base)
    } else {
        raw
    };
    (!name.is_empty() && !name.chars().any(char::is_control)).then(|| name.chars().take(128).collect())
}

fn identify(args: &[String]) -> Option<Harness> {
    let lower: Vec<String> = args.iter().map(|a| a.to_ascii_lowercase()).collect();
    let has = |needle: &str| lower.iter().any(|a| a.contains(needle));
    let executable = |name: &str| {
        lower.iter().any(|a| {
            a.rsplit('/').next().is_some_and(|base| base == name || base == format!("{name}.exe"))
        })
    };
    let harness = if executable("vllm") && lower.iter().any(|a| a == "serve")
        || has("vllm.entrypoints.openai.api_server")
    {
        Harness { name: "vLLM", default_port: 8000 }
    } else if has("sglang.launch_server") || has("sgl.launch_server") {
        Harness { name: "SGLang", default_port: 30000 }
    } else if executable("text-generation-launcher") {
        Harness { name: "TGI", default_port: 80 }
    } else if executable("trtllm-serve") || has("tensorrt_llm.serve") {
        Harness { name: "TensorRT-LLM", default_port: 8000 }
    } else if executable("tritonserver") {
        Harness { name: "TensorRT-LLM", default_port: 8002 }
    } else if executable("ollama") && lower.iter().any(|a| a == "serve") {
        Harness { name: "Ollama", default_port: 11434 }
    } else if executable("llama-server") {
        Harness { name: "llama.cpp", default_port: 8080 }
    } else if executable("lmdeploy")
        && lower.windows(2).any(|w| w == ["serve", "api_server"])
    {
        Harness { name: "LMDeploy", default_port: 23333 }
    } else if lower.iter().any(|a| a == "serve.server") && has("basalt") {
        // Basalt's HTTP front end (`python -m serve.server --engine-bin …/basalt`). The engine it
        // spawns (`basalt --serve`) listens on nothing, so it is deliberately not matched.
        Harness { name: "Basalt", default_port: 8080 }
    } else {
        return None;
    };
    Some(harness)
}

fn option_value<'a>(args: &'a [String], names: &[&str]) -> Option<&'a str> {
    for (i, arg) in args.iter().enumerate() {
        for name in names {
            if arg == name {
                return args.get(i + 1).map(String::as_str);
            }
            if let Some(value) = arg.strip_prefix(&format!("{name}=")) {
                return Some(value);
            }
        }
    }
    None
}

fn resolve_container_ports(counters: &mut [Counter]) {
    let containerized = counters.iter().any(|c| {
        std::fs::read_to_string(format!("/proc/{}/cgroup", c.pid))
            .is_ok_and(|s| ["docker", "kubepods", "containerd", "libpod"].iter().any(|k| s.contains(k)))
    });
    if !containerized {
        return;
    }
    for runtime in ["docker", "podman"] {
        let Ok((Some(0), ids, _)) = crate::collect::run_bounded(
            runtime,
            &["ps".into(), "-q".into()],
            None,
            Duration::from_secs(2),
        ) else { continue };
        let mut args = vec![
            "inspect".into(),
            "--format".into(),
            "{{.State.Pid}} {{range $port, $bindings := .NetworkSettings.Ports}}{{if $bindings}}{{$port}}={{(index $bindings 0).HostIp}}:{{(index $bindings 0).HostPort}},{{end}}{{end}}".into(),
        ];
        args.extend(String::from_utf8_lossy(&ids).split_whitespace().map(str::to_string));
        if args.len() == 3 {
            return;
        }
        let Ok((Some(0), output, _)) = crate::collect::run_bounded(
            runtime,
            &args,
            None,
            Duration::from_secs(2),
        ) else { continue };
        for line in String::from_utf8_lossy(&output).lines() {
            let mut fields = line.split_whitespace();
            let Some(pid) = fields.next().and_then(|p| p.parse::<u32>().ok()) else { continue };
            let mappings: Vec<&str> = fields.collect();
            for counter in counters.iter_mut().filter(|c| c.pid == pid) {
                let Some(port) = counter.endpoint.rsplit_once(':').and_then(|(_, p)| p.parse::<u16>().ok()) else { continue };
                let prefix = format!("{port}/tcp=");
                for mapping in &mappings {
                    let Some((host, published)) = mapping.strip_prefix(&prefix).and_then(|m| m.trim_end_matches(',').split_once(':')) else { continue };
                    let Ok(published) = published.parse::<u16>() else { continue };
                    let host = match host {
                        "" | "0.0.0.0" | "::" => "127.0.0.1",
                        other => other,
                    };
                    counter.connect_host = host.to_string();
                    counter.endpoint = format!("{host}:{published}");
                }
            }
        }
        return;
    }
}

pub fn sample(processes: &[Process]) -> Vec<Counter> {
    let mut discovered = discover(processes);
    resolve_container_ports(&mut discovered);
    std::thread::scope(|scope| {
        let handles: Vec<_> = discovered
            .into_iter()
            .map(|mut counter| {
                scope.spawn(move || {
                    let key = counter.api_key_file.as_deref().and_then(|path| owned_api_key(counter.pid, path));
                    if let Ok(body) = fetch_metrics(&counter.connect_host, &counter.endpoint, key.as_deref()) {
                        let metrics = parse_metrics(&body);
                        counter.active = metrics.active;
                        counter.queued = metrics.queued;
                        counter.prompt_total = metrics.prompt_total;
                        counter.generated_total = metrics.generated_total;
                        counter.native_tps = metrics.native_tps;
                        if !metrics.models.is_empty() {
                            counter.model = Some(metrics.models.join(", "));
                        }
                    }
                    counter
                })
            })
            .collect();
        handles.into_iter().filter_map(|h| h.join().ok()).collect()
    })
}

/// The key a server was started with (`--api-key-file`), read the way Basalt reads it: the file's
/// first line, trimmed. Only when that server process and the file belong to the user running ccc
/// (and, checked later on the connection itself, the listener that accepts the scrape): otherwise
/// another local user could start a look-alike naming one of our files, or take the port, and
/// receive its first line. A relative path is the server's own, from its working directory.
fn owned_api_key(pid: u32, path: &str) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let uid = unsafe { libc::geteuid() };
    if std::fs::metadata(format!("/proc/{pid}")).ok()?.uid() != uid {
        return None;
    }
    let path = if path.starts_with('/') { path.to_string() } else { format!("/proc/{pid}/cwd/{path}") };
    read_key_file(&path, Some(uid))
}

/// First line of a key file opened without blocking (a FIFO swapped in must not stall a sampler),
/// regular files only, owned by `owner` when given. The checks run on the open descriptor.
pub(crate) fn read_key_file(path: &str, owner: Option<u32>) -> Option<String> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || owner.is_some_and(|uid| meta.uid() != uid) {
        return None;
    }
    let mut head = Vec::new();
    file.take(8192).read_to_end(&mut head).ok()?;
    api_key_line(&String::from_utf8(head).ok()?)
}

/// Whether the socket that accepted this connection belongs to `uid`. Both ends of a local
/// connection appear in the kernel's tables, and the server's end (our peer address as its local
/// one, our address as its remote one) carries the owner of the listener that accepted it. Checked
/// on the open connection, just before a key is written: off the box, in another network namespace
/// (a container's published port) or on a port someone else owns, the key is not sent.
fn peer_is_ours(stream: &TcpStream, uid: u32, deadline: Instant) -> bool {
    let (Ok(client), Ok(server)) = (stream.local_addr(), stream.peer_addr()) else { return false };
    // Until the server accepts, its end has no socket inode, and some kernels (5.15, 6.1) report
    // such an end as root's. Wait briefly for the accept, then trust only an accepted end.
    let until = deadline.min(Instant::now() + Duration::from_millis(500));
    loop {
        let tables = ["/proc/net/tcp", "/proc/net/tcp6"].map(|p| std::fs::read_to_string(p).unwrap_or_default());
        match peer_owner_in(&tables, client, server) {
            Some(owner) => return owner == uid,
            None if Instant::now() >= until => return false,
            None => std::thread::sleep(Duration::from_millis(10)),
        }
    }
}

/// Owner of the server's end of this connection, once accepted (a nonzero socket inode); None
/// while it is unaccepted or absent from our tables.
fn peer_owner_in(tables: &[String], client: SocketAddr, server: SocketAddr) -> Option<u32> {
    let server_end = Some((canonical_ip(server.ip()), server.port()));
    let client_end = Some((canonical_ip(client.ip()), client.port()));
    for row in tables.iter().flat_map(|t| t.lines().skip(1)) {
        let f: Vec<&str> = row.split_whitespace().collect();
        if f.len() >= 10 && tcp_endpoint(f[1]) == server_end && tcp_endpoint(f[2]) == client_end {
            return if f[9] == "0" { None } else { f[7].parse::<u32>().ok() };
        }
    }
    None
}

fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(IpAddr::V6(v6)),
        v4 => v4,
    }
}

/// A `/proc/net/tcp{,6}` address: hex words, each printed in native byte order, then a hex port.
fn tcp_endpoint(field: &str) -> Option<(IpAddr, u16)> {
    let (addr_hex, port_hex) = field.split_once(':')?;
    let port = u16::from_str_radix(port_hex, 16).ok()?;
    let words = (0..addr_hex.len() / 8)
        .map(|i| addr_hex.get(i * 8..i * 8 + 8).and_then(|w| u32::from_str_radix(w, 16).ok()).map(u32::to_ne_bytes))
        .collect::<Option<Vec<[u8; 4]>>>()?;
    let addr = match words.as_slice() {
        [w] if addr_hex.len() == 8 => IpAddr::from(*w),
        [a, b, c, d] if addr_hex.len() == 32 => {
            let mut bytes = [0u8; 16];
            for (i, w) in [a, b, c, d].iter().enumerate() {
                bytes[i * 4..i * 4 + 4].copy_from_slice(&w[..]);
            }
            IpAddr::from(bytes)
        }
        _ => return None,
    };
    Some((canonical_ip(addr), port))
}

/// First line of a key file, trimmed; None when empty or when it holds characters a header
/// cannot carry (a CR/LF there would inject headers).
pub(crate) fn api_key_line(text: &str) -> Option<String> {
    let key = text.lines().next()?.trim();
    (!key.is_empty() && key.len() <= 4096 && !key.chars().any(char::is_control)).then(|| key.to_string())
}

fn fetch_metrics(host: &str, endpoint: &str, bearer: Option<&str>) -> Result<String, String> {
    let port = endpoint
        .rsplit_once(':')
        .and_then(|(_, p)| p.parse::<u16>().ok())
        .ok_or("invalid listener port")?;
    // One deadline from connect to the last byte: a listener that trickles bytes, in its headers
    // or its body, cannot hold the sampler.
    let deadline = Instant::now() + Duration::from_millis(1500);
    let mut stream = TcpStream::connect_timeout(
        &std::net::SocketAddr::new(
            host.parse().map_err(|_| "only numeric local listen addresses are supported")?,
            port,
        ),
        Duration::from_millis(750),
    )
    .map_err(|e| e.to_string())?;
    stream.set_write_timeout(Some(Duration::from_millis(750))).ok();
    // The key is decided on this very connection: only if the socket that accepted it is ours.
    let bearer = bearer.filter(|_| peer_is_ours(&stream, unsafe { libc::geteuid() }, deadline));
    let auth = bearer.map(|key| format!("Authorization: Bearer {key}\r\n")).unwrap_or_default();
    write!(stream, "GET /metrics HTTP/1.1\r\nHost: {endpoint}\r\nAccept: text/plain\r\n{auth}Connection: close\r\n\r\n")
        .map_err(|e| e.to_string())?;
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 16384];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err("metrics response too slow".to_string());
        }
        stream.set_read_timeout(Some(left.min(Duration::from_millis(750)))).ok();
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                bytes.extend_from_slice(&chunk[..n]);
                if bytes.len() > MAX_METRICS_BYTES {
                    return Err("metrics response too large".to_string());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                return Err("metrics response too slow".to_string());
            }
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset && !bytes.is_empty() => break,
            Err(e) => return Err(e.to_string()),
        }
    }
    let split = bytes.windows(4).position(|w| w == b"\r\n\r\n").ok_or("incomplete HTTP response")?;
    let head = String::from_utf8_lossy(&bytes[..split]);
    let body = &bytes[split + 4..];
    if !head.lines().next().is_some_and(|line| line.contains(" 200 ")) {
        return Err("metrics endpoint did not return HTTP 200".to_string());
    }
    if let Some(length) = head.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("content-length").then(|| value.trim().parse::<usize>().ok())?
    }) {
        if body.len() != length {
            return Err("incomplete HTTP body".to_string());
        }
    }
    let body = if head.to_ascii_lowercase().contains("transfer-encoding: chunked") {
        decode_chunked(body)?
    } else {
        body.to_vec()
    };
    Ok(String::from_utf8_lossy(&body).into_owned())
}

/// Chunked transfer decoding on bytes, with checked lengths: sizes come from the peer, so they
/// must never index past the buffer, split a UTF-8 character, or overflow.
fn decode_chunked(mut body: &[u8]) -> Result<Vec<u8>, String> {
    let mut decoded = Vec::new();
    loop {
        let line_end = body.windows(2).position(|w| w == b"\r\n").ok_or("bad chunk header")?;
        let header = std::str::from_utf8(&body[..line_end]).map_err(|_| "bad chunk header")?;
        let size = usize::from_str_radix(header.split(';').next().unwrap_or("").trim(), 16)
            .map_err(|_| "bad chunk size")?;
        let rest = &body[line_end + 2..];
        if size == 0 {
            // Optional trailers, then the blank line that ends the body: without it, truncated.
            let complete = rest.starts_with(b"\r\n") || rest.windows(4).any(|w| w == b"\r\n\r\n");
            return if complete { Ok(decoded) } else { Err("truncated chunked body".to_string()) };
        }
        let end = size.checked_add(2).filter(|&end| end <= rest.len()).ok_or("truncated chunk")?;
        if decoded.len().saturating_add(size) > MAX_METRICS_BYTES {
            return Err("oversized chunk".to_string());
        }
        if &rest[size..end] != b"\r\n" {
            return Err("bad chunk terminator".to_string());
        }
        decoded.extend_from_slice(&rest[..size]);
        body = &rest[end..];
    }
}

pub(crate) fn parse_metrics(text: &str) -> Metrics {
    let mut metrics = Metrics::default();
    for line in text.lines() {
        apply_line(&mut metrics, line);
    }
    metrics
}

/// The same metrics split by the value of one label, e.g. a router's `spark_upstream`, which it
/// adds to every engine sample it re-exports. Lines without that label are left out.
pub(crate) fn parse_metrics_by(text: &str, label: &str) -> HashMap<String, Metrics> {
    let mut groups: HashMap<String, Metrics> = HashMap::new();
    for line in text.lines() {
        if line.starts_with('#') || !line.contains('{') {
            continue;
        }
        if let Some(key) = label_value(line, label) {
            apply_line(groups.entry(key).or_default(), line);
        }
    }
    groups
}

/// Value of `label` in a Prometheus sample line's `{…}` set, with `\"`, `\\` and `\n` unescaped.
pub(crate) fn label_value(line: &str, label: &str) -> Option<String> {
    let name_end = line.find(['{', ' ', '\t'])?;
    let mut rest = line[name_end..].trim_start().strip_prefix('{')?;
    loop {
        rest = rest.trim_start_matches([',', ' ']);
        if rest.is_empty() || rest.starts_with('}') {
            return None;
        }
        let eq = rest.find('=')?;
        let key = rest[..eq].trim();
        let quoted = rest[eq + 1..].trim_start().strip_prefix('"')?;
        let mut chars = quoted.char_indices();
        let mut value = String::new();
        let mut end = None;
        while let Some((i, c)) = chars.next() {
            match c {
                '\\' => match chars.next()?.1 {
                    'n' => value.push('\n'),
                    other => value.push(other),
                },
                '"' => {
                    end = Some(i);
                    break;
                }
                _ => value.push(c),
            }
        }
        let end = end?;
        if key == label {
            return Some(value);
        }
        rest = &quoted[end + 1..];
    }
}

/// A sample's value: the first field after its `{labels}` (which may hold spaces and braces inside
/// quotes). An optional timestamp may follow the value and must not be read in its place.
fn sample_value(rest: &str) -> Option<f64> {
    let mut rest = rest.trim_start();
    if rest.starts_with('{') {
        let (mut quoted, mut escaped) = (false, false);
        let close = rest.char_indices().find_map(|(i, c)| {
            match c {
                _ if escaped => escaped = false,
                '\\' if quoted => escaped = true,
                '"' => quoted = !quoted,
                '}' if !quoted => return Some(i),
                _ => {}
            }
            None
        })?;
        rest = &rest[close + 1..];
    }
    rest.split_whitespace().next()?.parse::<f64>().ok().filter(|v| v.is_finite())
}

/// The engine a metric name belongs to.
fn family_of(name: &str) -> Option<&'static str> {
    const PREFIXES: [(&str, &str); 9] = [
        ("vllm:", "vLLM"),
        ("sglang:", "SGLang"),
        ("basalt_", "Basalt"),
        ("tgi_", "TGI"),
        ("trt_llm:", "TensorRT-LLM"),
        ("nv_trt_llm", "TensorRT-LLM"),
        ("ollama", "Ollama"),
        ("llamacpp:", "llama.cpp"),
        ("lmdeploy:", "LMDeploy"),
    ];
    PREFIXES.iter().find(|(prefix, _)| name.starts_with(prefix)).map(|(_, family)| *family)
}

fn apply_line(metrics: &mut Metrics, line: &str) {
    if line.starts_with('#') || line.trim().is_empty() {
        return;
    }
    let name_end = line.find(['{', ' ', '\t']);
    let Some(name_end) = name_end else { return };
    let name = &line[..name_end];
    let Some(value) = sample_value(&line[name_end..]) else { return };
    let generated = matches!(
        name,
        "vllm:generation_tokens_total"
            | "vllm:generation_tokens"
            | "sglang:generation_tokens_total"
            | "sglang:generated_tokens_total"
            | "tgi_request_generated_tokens_total"
            | "tgi_request_generated_tokens_sum"
            | "trt_llm:generation_tokens_total"
            | "nv_trt_llm_generation_tokens_total"
            | "ollama_generated_tokens_total"
            | "ollama:generation_tokens_total"
            | "ollama:eval_count_total"
            | "llamacpp:tokens_predicted_total"
            | "llamacpp:tokens_predicted"
            | "lmdeploy:generation_tokens_total"
            | "basalt_generation_tokens_total"
    );
    let prompt = matches!(
        name,
        "vllm:prompt_tokens_total"
            | "vllm:prompt_tokens"
            | "sglang:prompt_tokens_total"
            | "tgi_request_input_tokens_total"
            | "tgi_request_input_length_sum"
            | "trt_llm:prompt_tokens_total"
            | "nv_trt_llm_prompt_tokens_total"
            | "ollama_prompt_tokens_total"
            | "ollama:prompt_tokens_total"
            | "ollama:prompt_eval_count_total"
            | "llamacpp:prompt_tokens_total"
            | "lmdeploy:prompt_tokens_total"
            | "basalt_prompt_tokens_total"
    );
    let active = matches!(
        name,
        "vllm:num_requests_running"
            | "sglang:num_running_reqs"
            | "tgi_batch_current_size"
            | "ollama_active_requests"
            | "ollama:num_requests_running"
            | "llamacpp:requests_processing"
            | "lmdeploy:num_requests_running"
            | "basalt_requests_running"
    );
    let queued = matches!(
        name,
        "vllm:num_requests_waiting"
            | "sglang:num_queue_reqs"
            | "tgi_queue_size"
            | "ollama_pending_requests"
            | "llamacpp:requests_deferred"
            | "lmdeploy:num_requests_waiting"
            | "basalt_requests_waiting"
    );
    add(&mut metrics.generated_total, value, generated);
    add(&mut metrics.prompt_total, value, prompt);
    add(&mut metrics.active, value, active);
    add(&mut metrics.queued, value, queued);
    if name == "sglang:gen_throughput" {
        metrics.native_tps = Some(value.max(0.0));
    }
    // Basalt's live decode gauge, per model: summed like the counters. It drives Basalt's OUT 5S
    // (see counters_settle_at_request_end).
    add(&mut metrics.native_tps, value, name == "basalt_decode_tokens_per_second");
    let mut runtime = false;
    if name == "nv_trt_llm_runtime_metrics" {
        if line.contains("metric_type=\"num_requests_running\"") {
            add(&mut metrics.active, value, true);
            runtime = true;
        } else if line.contains("metric_type=\"num_requests_waiting\"") {
            add(&mut metrics.queued, value, true);
            runtime = true;
        }
    }
    if generated || prompt || active || queued || runtime {
        metrics.family = metrics.family.or(family_of(name));
        if let Some(model) = label_value(line, "model_name").as_deref().and_then(tidy_model) {
            // A display list: a few names at most, so a hostile page cannot make it quadratic.
            if metrics.models.len() < 16 && !metrics.models.contains(&model) {
                metrics.models.push(model);
            }
        }
    }
}

fn add(slot: &mut Option<f64>, value: f64, matches: bool) {
    if matches {
        *slot = Some(slot.unwrap_or(0.0) + value.max(0.0));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn process(args: &[&str]) -> Process {
        Process { pid: 42, args: args.iter().map(|s| s.to_string()).collect() }
    }

    #[test]
    fn discovers_major_harnesses_and_ports() {
        let cases = [
            (vec!["vllm", "serve", "model", "--port=8001"], "vLLM", "127.0.0.1:8001"),
            (vec!["python", "-m", "sglang.launch_server"], "SGLang", "127.0.0.1:30000"),
            (vec!["text-generation-launcher", "--port", "3000"], "TGI", "127.0.0.1:3000"),
            (vec!["trtllm-serve", "model"], "TensorRT-LLM", "127.0.0.1:8000"),
            (vec!["tritonserver", "--model-repository=/models"], "TensorRT-LLM", "127.0.0.1:8002"),
            (vec!["ollama", "serve"], "Ollama", "127.0.0.1:11434"),
            (vec!["llama-server", "--host", "0.0.0.0"], "llama.cpp", "127.0.0.1:8080"),
            (vec!["lmdeploy", "serve", "api_server"], "LMDeploy", "127.0.0.1:23333"),
        ];
        for (args, harness, endpoint) in cases {
            let found = discover(&[process(&args)]);
            assert_eq!(found.len(), 1, "{args:?}");
            assert_eq!(found[0].harness, harness);
            assert_eq!(found[0].endpoint, endpoint);
        }
    }

    #[test]
    fn ignores_workers_and_deduplicates_listeners() {
        let procs = vec![
            process(&["python", "-m", "vllm.entrypoints.openai.api_server", "--port", "8000"]),
            process(&["python", "-m", "vllm.entrypoints.openai.api_server", "--port", "8000"]),
            process(&["python", "-m", "vllm.v1.engine.core"]),
            process(&["python", "train.py"]),
        ];
        assert_eq!(discover(&procs).len(), 1);
    }

    #[test]
    fn parses_labeled_multiprocess_metrics() {
        let parsed = parse_metrics(
            "# HELP x\nvllm:generation_tokens_total{model_name=\"m\",worker=\"0\"} 100\n\
             vllm:generation_tokens_total{model_name=\"m\",worker=\"1\"} 50\n\
             vllm:prompt_tokens_total{model_name=\"m\"} 500\n\
             vllm:num_requests_running{model_name=\"m\"} 2\n\
             vllm:num_requests_waiting{model_name=\"m\"} 3\n",
        );
        assert_eq!(parsed.generated_total, Some(150.0));
        assert_eq!(parsed.prompt_total, Some(500.0));
        assert_eq!(parsed.active, Some(2.0));
        assert_eq!(parsed.queued, Some(3.0));
    }

    #[test]
    fn parses_other_harness_token_metrics() {
        let parsed = parse_metrics(
            "tgi_request_generated_tokens_sum 10\ntgi_request_input_length_sum 20\n\
             llamacpp:tokens_predicted_total 30\nllamacpp:prompt_tokens_total 40\n\
             ollama:eval_count_total 50\nollama:prompt_eval_count_total 60\n\
             trt_llm:generation_tokens_total 70\ntrt_llm:prompt_tokens_total 80\n\
             lmdeploy:generation_tokens_total 90\nlmdeploy:prompt_tokens_total 100\n",
        );
        assert_eq!(parsed.generated_total, Some(250.0));
        assert_eq!(parsed.prompt_total, Some(300.0));
    }

    #[test]
    fn rates_warm_up_and_handle_counter_resets() {
        let mut baseline = Baseline::new();
        let mut counter = Counter {
            harness: "vLLM".into(), endpoint: "127.0.0.1:8000".into(), connect_host: "127.0.0.1".into(),
            pid: 1, active: Some(1.0), queued: None, prompt_total: Some(10.0), generated_total: Some(20.0), native_tps: None, ..Counter::default()
        };
        assert_eq!(baseline.rates(1.0, &[counter.clone()])[0].output_tps, None);
        baseline.commit(0.0, &[counter.clone()]);
        counter.generated_total = Some(80.0);
        counter.prompt_total = Some(40.0);
        let rows = baseline.rates(2.0, &[counter.clone()]);
        assert_eq!(rows[0].output_tps, Some(30.0));
        assert_eq!(rows[0].prompt_tps, Some(15.0));
        baseline.commit(2.0, &[counter.clone()]);
        counter.generated_total = Some(2.0);
        assert_eq!(baseline.rates(1.0, &[counter])[0].output_tps, None);
    }

    #[test]
    fn rolling_window_smooths_idle_ticks_and_missed_scrapes() {
        let mut baseline = Baseline::new();
        let mut counter = Counter {
            harness: "vLLM".into(), endpoint: "127.0.0.1:8000".into(), connect_host: "127.0.0.1".into(),
            pid: 1, active: Some(1.0), queued: None, prompt_total: Some(0.0), generated_total: Some(0.0), native_tps: None, ..Counter::default()
        };
        baseline.commit(0.0, &[counter.clone()]);
        counter.generated_total = Some(100.0);
        let active = baseline.rates(1.0, &[counter.clone()]);
        assert_eq!(active[0].output_tps, Some(100.0));
        baseline.commit(1.0, &[counter.clone()]);
        let idle = baseline.rates(1.0, &[counter.clone()]);
        assert_eq!(idle[0].output_tps, Some(50.0));
        baseline.commit(1.0, &[counter.clone()]);
        counter.prompt_total = None;
        counter.generated_total = None;
        assert_eq!(baseline.rates(1.0, &[counter.clone()])[0].output_tps, Some(50.0));
        baseline.commit(1.0, &[counter.clone()]);
        counter.prompt_total = Some(0.0);
        counter.generated_total = Some(100.0);
        assert_eq!(baseline.rates(1.0, &[counter])[0].output_tps, Some(25.0));
    }

    fn vllm(generated: f64, active: f64) -> Counter {
        Counter {
            harness: "vLLM".into(), endpoint: "127.0.0.1:8000".into(), connect_host: "127.0.0.1".into(),
            pid: 1, active: Some(active), queued: None, prompt_total: Some(0.0), generated_total: Some(generated),
            native_tps: None, ..Counter::default()
        }
    }

    #[test]
    fn long_windows_and_lifetime_average_track_a_rate_change() {
        // 100 tok/s for 15 minutes, then 20 tok/s for 5 minutes, sampled every second.
        let mut baseline = Baseline::new();
        let mut total = 0.0;
        baseline.commit(0.0, &[vllm(total, 1.0)]);
        for second in 0..1200 {
            total += if second < 900 { 100.0 } else { 20.0 };
            let counter = vllm(total, 1.0);
            if second == 1199 {
                let row = &baseline.rates(1.0, &[counter.clone()])[0];
                let close = |value: Option<f64>, want: f64| (value.unwrap() - want).abs() < 0.01;
                assert!(close(row.output_tps, 20.0), "{:?}", row.output_tps);
                assert!(close(row.output_1m_tps, 20.0), "{:?}", row.output_1m_tps);
                assert!(close(row.output_5m_tps, 20.0), "{:?}", row.output_5m_tps);
                // 15 min = 10 min at 100 + 5 min at 20
                assert!(close(row.output_15m_tps, (600.0 * 100.0 + 300.0 * 20.0) / 900.0), "{:?}", row.output_15m_tps);
                assert!(close(row.output_avg_tps, (900.0 * 100.0 + 300.0 * 20.0) / 1200.0), "{:?}", row.output_avg_tps);
                assert!(close(row.output_min_tps, 20.0) && close(row.output_max_tps, 100.0));
            }
            baseline.commit(1.0, &[counter]);
        }
    }

    #[test]
    fn min_and_max_ignore_idle_and_edge_windows() {
        let mut baseline = Baseline::new();
        let mut total = 0.0;
        baseline.commit(0.0, &[vllm(total, 0.0)]);
        // idle 30 s, then a 10 s burst at 60 tok/s, then idle again
        for second in 0..60 {
            let busy = (30..40).contains(&second);
            if busy {
                total += 60.0;
            }
            baseline.commit(1.0, &[vllm(total, if busy { 1.0 } else { 0.0 })]);
        }
        let row = &baseline.rates(1.0, &[vllm(total, 0.0)])[0];
        assert_eq!(row.output_min_tps, Some(60.0), "a window straddling idle time must not count");
        assert_eq!(row.output_max_tps, Some(60.0));
        assert_eq!(row.output_tps, Some(0.0));
        let avg = row.output_avg_tps.unwrap();
        assert!((avg - 600.0 / 61.0).abs() < 0.01, "lifetime average includes idle time: {avg}");
    }

    #[test]
    fn counter_reset_keeps_lifetime_figures_and_restarts_windows() {
        let mut baseline = Baseline::new();
        baseline.commit(0.0, &[vllm(0.0, 1.0)]);
        for second in 1..=10 {
            baseline.commit(1.0, &[vllm(50.0 * second as f64, 1.0)]);
        }
        // the server restarted: counters fall back to zero and 5 tokens were made since
        let row = &baseline.rates(1.0, &[vllm(5.0, 1.0)])[0];
        assert_eq!(row.output_tps, None);
        assert_eq!(row.output_5m_tps, None);
        assert!((row.output_avg_tps.unwrap() - 505.0 / 11.0).abs() < 0.01, "{:?}", row.output_avg_tps);
        assert_eq!((row.output_min_tps, row.output_max_tps), (Some(50.0), Some(50.0)));
        baseline.commit(1.0, &[vllm(5.0, 1.0)]);
        // rates() and commit() agree: an idle second after the reset tick only adds time
        let row = &baseline.rates(1.0, &[vllm(5.0, 0.0)])[0];
        assert!((row.output_avg_tps.unwrap() - 505.0 / 12.0).abs() < 0.01, "{:?}", row.output_avg_tps);
        let row = &baseline.rates(1.0, &[vllm(45.0, 1.0)])[0];
        assert_eq!(row.output_1m_tps, Some(40.0));
        assert_eq!(row.output_tps, Some(40.0), "the 5 s window must not stretch over the cleared history");
        // the first windows after the restart are not a 5 s busy stretch yet: MIN stays at 50
        let mut total = 5.0;
        for _ in 0..3 {
            total += 40.0;
            assert_eq!(baseline.rates(1.0, &[vllm(total, 1.0)])[0].output_min_tps, Some(50.0));
            baseline.commit(1.0, &[vllm(total, 1.0)]);
        }
    }

    #[test]
    fn a_missed_scrape_or_long_gap_cannot_count_as_a_busy_window() {
        // review of #8: idle, one busy sample, then 30 s with no data and only 60 tokens
        for missed_scrape in [true, false] {
            let mut baseline = Baseline::new();
            baseline.commit(0.0, &[vllm(0.0, 0.0)]);
            for _ in 0..10 {
                baseline.commit(1.0, &[vllm(0.0, 0.0)]);
            }
            baseline.commit(1.0, &[vllm(60.0, 1.0)]);
            let row = if missed_scrape {
                let mut gone = vllm(0.0, 1.0);
                gone.prompt_total = None;
                gone.generated_total = None;
                for _ in 0..30 {
                    baseline.commit(1.0, &[gone.clone()]);
                }
                baseline.rates(1.0, &[vllm(120.0, 1.0)])[0].clone()
            } else {
                baseline.rates(31.0, &[vllm(120.0, 1.0)])[0].clone()
            };
            assert_eq!((row.output_min_tps, row.output_max_tps), (None, None), "missed_scrape={missed_scrape}");
        }
    }

    #[test]
    fn a_short_missed_scrape_ends_the_busy_stretch() {
        // 3 missed 1 s scrapes stay under the 10 s gap limit, so only the missed-path clear protects MIN
        let mut baseline = Baseline::new();
        let mut total = 0.0;
        baseline.commit(0.0, &[vllm(total, 1.0)]);
        for _ in 0..10 {
            total += 50.0;
            baseline.commit(1.0, &[vllm(total, 1.0)]);
        }
        let mut gone = vllm(0.0, 1.0);
        gone.prompt_total = None;
        gone.generated_total = None;
        for _ in 0..3 {
            baseline.commit(1.0, &[gone.clone()]);
        }
        for _ in 0..5 {
            total += 5.0; // a stalled server: the gap and these windows are far below 50 tok/s
            assert_eq!(baseline.rates(1.0, &[vllm(total, 1.0)])[0].output_min_tps, Some(50.0));
            baseline.commit(1.0, &[vllm(total, 1.0)]);
        }
    }

    #[test]
    fn without_an_active_gauge_the_tail_of_a_burst_is_not_busy() {
        let mut baseline = Baseline::new();
        let mut counter = vllm(0.0, 0.0);
        counter.active = None;
        baseline.commit(0.0, &[counter.clone()]);
        let mut total = 0.0;
        for second in 0..40 {
            if second < 20 {
                total += 60.0;
            }
            counter.generated_total = Some(total);
            baseline.commit(1.0, &[counter.clone()]);
        }
        let row = &baseline.rates(1.0, &[counter])[0];
        assert_eq!((row.output_min_tps, row.output_max_tps), (Some(60.0), Some(60.0)));
    }

    #[test]
    fn a_reset_hidden_by_a_missing_counter_is_still_caught() {
        let mut baseline = Baseline::new();
        baseline.commit(0.0, &[vllm(0.0, 1.0)]);
        for second in 1..=10 {
            baseline.commit(1.0, &[vllm(50.0 * second as f64, 1.0)]);
        }
        // generated disappears for 20 s while prompt is still scraped, then returns after a restart
        let mut partial = vllm(0.0, 1.0);
        partial.generated_total = None;
        for _ in 0..20 {
            baseline.commit(1.0, &[partial.clone()]);
        }
        assert_eq!(baseline.rates(1.0, &[partial.clone()])[0].output_tps, None, "no stale hold without the counter");
        baseline.commit(1.0, &[vllm(10.0, 1.0)]);
        let row = &baseline.rates(1.0, &[vllm(20.0, 1.0)])[0];
        assert_eq!(row.output_1m_tps, Some(10.0));
        assert_eq!(row.output_15m_tps, Some(10.0));
        // the 20 s gap counts toward the lifetime average (idle time included)
        let avg = row.output_avg_tps.unwrap();
        assert!((avg - 520.0 / 32.0).abs() < 0.01, "{avg}");
    }

    #[test]
    fn rolling_rate_is_independent_of_sample_interval() {
        let mut baseline = Baseline::new();
        let mut counter = Counter {
            harness: "vLLM".into(), endpoint: "127.0.0.1:8000".into(), connect_host: "127.0.0.1".into(),
            pid: 1, active: Some(1.0), queued: None, prompt_total: Some(0.0), generated_total: Some(0.0), native_tps: None, ..Counter::default()
        };
        baseline.commit(0.0, &[counter.clone()]);
        for tick in 0..12 {
            counter.generated_total = Some(counter.generated_total.unwrap() + 100.0);
            let rows = baseline.rates(2.0, &[counter.clone()]);
            assert_eq!(rows[0].output_tps, Some(50.0));
            for long in [rows[0].output_1m_tps, rows[0].output_5m_tps, rows[0].output_15m_tps, rows[0].output_avg_tps] {
                assert_eq!(long, Some(50.0), "tick {tick}");
            }
            // MIN/MAX wait until a whole 5 s window lies inside the busy stretch (third 2 s tick).
            let expected = if tick < 2 { None } else { Some(50.0) };
            assert_eq!((rows[0].output_min_tps, rows[0].output_max_tps), (expected, expected), "tick {tick}");
            baseline.commit(2.0, &[counter.clone()]);
        }
    }

    #[test]
    fn samples_real_http_metrics_and_computes_rates() {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            for total in [100, 100, 160] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = Vec::new();
                let mut chunk = [0u8; 256];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = stream.read(&mut chunk).unwrap();
                    if n == 0 { break; }
                    request.extend_from_slice(&chunk[..n]);
                }
                let body = format!("vllm:generation_tokens_total{{model=\"m\"}} {total}\nvllm:num_requests_running{{model=\"m\"}} 2\n");
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
                stream.flush().unwrap();
            }
        });
        let process = process(&["vllm", "serve", "model", "--port", &port.to_string()]);
        let body = fetch_metrics("127.0.0.1", &format!("127.0.0.1:{port}"), None).unwrap();
        assert_eq!(parse_metrics(&body).generated_total, Some(100.0));
        let first = sample(&[process.clone()]);
        assert_eq!(first[0].generated_total, Some(100.0));
        assert_eq!(first[0].active, Some(2.0));
        let second = sample(&[process]);
        server.join().unwrap();
        let mut baseline = Baseline::new();
        baseline.commit(0.0, &first);
        let rows = baseline.rates(2.0, &second);
        assert_eq!(rows[0].output_tps, Some(30.0));
    }

    #[test]
    fn native_rate_is_fallback_only() {
        let mut counter = discover(&[process(&["python", "-m", "sglang.launch_server"])])[0].clone();
        counter.native_tps = Some(88.0);
        assert_eq!(Baseline::new().rates(1.0, &[counter])[0].output_tps, Some(88.0));
    }

    #[test]
    fn sample_values_skip_labels_and_ignore_timestamps() {
        // A trailing millisecond timestamp is optional in the exposition format; read as the value
        // it would make an idle engine look like it generates ~1000 tokens/sec.
        let m = parse_metrics(
            "vllm:generation_tokens_total{model_name=\"a} b\",engine=\"0\"} 100 1700000000000\n\
             vllm:num_requests_running 2 1700000000000\n\
             vllm:num_requests_waiting {model_name=\"m\"} 3\n",
        );
        assert_eq!(m.generated_total, Some(100.0));
        assert_eq!(m.active, Some(2.0));
        assert_eq!(m.queued, Some(3.0), "whitespace may separate a name from its labels");
        assert_eq!(m.models, ["a} b", "m"]);
    }

    #[test]
    fn chunked_bodies_from_a_hostile_peer_are_errors_not_panics() {
        assert_eq!(decode_chunked(b"4\r\nab\xc3\xa9\r\n0\r\n\r\n").unwrap(), "ab\u{e9}".as_bytes());
        assert!(decode_chunked(b"3\r\nab\xc3\xa9\r\n0\r\n\r\n").is_err(), "a size that splits a character");
        assert!(decode_chunked(format!("{:x}\r\nab\r\n", usize::MAX).as_bytes()).is_err(), "no overflow");
        assert!(decode_chunked(b"zz\r\n").is_err());
        assert!(decode_chunked(b"5\r\nab").is_err());
        assert!(decode_chunked(b"2\r\nab\r\n0\r\n").is_err(), "the blank line after the last chunk is required");
        assert_eq!(decode_chunked(b"2\r\nab\r\n0\r\nX-Trailer: 1\r\n\r\n").unwrap(), b"ab");
    }

    #[test]
    fn a_key_goes_only_over_a_connection_accepted_by_a_socket_we_own() {
        // /proc/net/tcp{,6} rows; the kernel prints each address word as a native-endian u32.
        let v4 = |ip: [u8; 4], port: u16| format!("{:08X}:{port:04X}", u32::from_ne_bytes(ip));
        let v6 = |ip: std::net::Ipv6Addr, port: u16| -> String {
            let words: String =
                ip.octets().chunks(4).map(|w| format!("{:08X}", u32::from_ne_bytes([w[0], w[1], w[2], w[3]]))).collect();
            format!("{words}:{port:04X}")
        };
        let row_ino = |local: String, remote: String, uid: u32, inode: u32| {
            format!("   0: {local} {remote} 01 00000000:00000000 00:00000000 00000000 {uid:>5} 0 {inode} 1\n")
        };
        let row = |local: String, remote: String, uid: u32| row_ino(local, remote, uid, 4242);
        let table = |rows: Vec<String>| format!("  sl  local_address rem_address st ...\n{}", rows.concat());
        let (me, root) = (1000, 0);
        let client: SocketAddr = "127.0.0.1:50000".parse().unwrap();
        let server: SocketAddr = "127.0.0.1:8060".parse().unwrap();
        let ours = |tcp: Vec<String>, tcp6: Vec<String>| peer_owner_in(&[table(tcp), table(tcp6)], client, server) == Some(me);
        let lo = [127, 0, 0, 1];
        // our own end of the connection (local = client) never decides it; the server's end does
        assert!(ours(vec![row(v4(lo, 50000), v4(lo, 8060), me), row(v4(lo, 8060), v4(lo, 50000), me)], vec![]));
        assert!(!ours(vec![row(v4(lo, 50000), v4(lo, 8060), me), row(v4(lo, 8060), v4(lo, 50000), root)], vec![]));
        // no server end in our tables: off the box, or DNAT into a container's namespace
        assert!(!ours(vec![row(v4(lo, 50000), v4(lo, 8060), me)], vec![]));
        // another connection to the same port is not this one
        assert!(!ours(vec![row(v4(lo, 8060), v4(lo, 50001), me)], vec![]));
        // not accepted yet: no inode, and 5.15/6.1 kernels report such an end as root's
        let pending = vec![row_ino(v4(lo, 8060), v4(lo, 50000), root, 0)];
        assert_eq!(peer_owner_in(&[table(pending), String::new()], client, server), None);
        // a dual-stack listener shows its end in tcp6 as IPv4-mapped
        let mapped = |port| v6("::ffff:127.0.0.1".parse().unwrap(), port);
        assert!(ours(vec![], vec![row(mapped(8060), mapped(50000), me)]));
        // and the same check over IPv6
        let (c6, s6): (SocketAddr, SocketAddr) = ("[::1]:50000".parse().unwrap(), "[::1]:8060".parse().unwrap());
        let one = std::net::Ipv6Addr::LOCALHOST;
        assert_eq!(peer_owner_in(&[String::new(), table(vec![row(v6(one, 8060), v6(one, 50000), me)])], c6, s6), Some(me));
        // a live connection to a listener this test owns, accepted as a server would
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let accepted = std::thread::spawn(move || listener.accept().map(|(s, _)| s));
        let deadline = Instant::now() + Duration::from_secs(2);
        assert!(peer_is_ours(&stream, unsafe { libc::geteuid() }, deadline));
        assert!(!peer_is_ours(&stream, unsafe { libc::geteuid() }.wrapping_add(1), deadline));
        drop(accepted.join());
    }

    #[test]
    fn a_listener_that_trickles_bytes_cannot_hold_the_sampler() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\n");
            for _ in 0..25 {
                std::thread::sleep(Duration::from_millis(100));
                if stream.write_all(b"X").is_err() {
                    break;
                }
            }
        });
        let started = Instant::now();
        let result = fetch_metrics("127.0.0.1", &format!("127.0.0.1:{port}"), None);
        assert!(result.unwrap_err().contains("too slow"));
        assert!(started.elapsed() < Duration::from_millis(2300), "{:?}", started.elapsed());
        server.join().unwrap();
    }

    #[test]
    fn basalt_without_its_decode_gauge_shows_no_live_rate_rather_than_counter_spikes() {
        let basalt = |generated: f64| Counter {
            harness: "Basalt".into(), endpoint: "127.0.0.1:8060".into(), generated_total: Some(generated),
            ..Counter::default()
        };
        let mut b = Baseline::new();
        b.commit(0.0, &[basalt(0.0)]);
        assert_eq!(b.rates(1.0, &[basalt(1200.0)])[0].output_tps, None, "a request-end jump is not a live rate");
    }

    #[test]
    fn key_files_must_be_regular_files_and_never_block() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("fifo");
        let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        assert_eq!(read_key_file(fifo.to_str().unwrap(), None), None, "a FIFO returns at once, with no key");
        let file = dir.path().join("key");
        std::fs::write(&file, "abc\n").unwrap();
        assert_eq!(read_key_file(file.to_str().unwrap(), None).as_deref(), Some("abc"));
        assert_eq!(read_key_file(file.to_str().unwrap(), Some(u32::MAX - 7)), None, "the owner must match");
    }

    fn basalt_front(port: u16, key_file: Option<&str>) -> Vec<String> {
        let mut args: Vec<String> = [
            "/opt/basalt-v0.7.3/.venv/bin/python", "-m", "serve.server",
            "--engine-bin", "/opt/basalt-v0.7.3/bin/basalt",
            "--model", "/models/Qwen4-35B-A3B-MXFP8.basalt", "--alias", "qwen4-35b-a3b",
            "--host", "127.0.0.1", "--port",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        args.push(port.to_string());
        if let Some(path) = key_file {
            args.extend(["--api-key-file".to_string(), path.to_string()]);
        }
        args
    }

    #[test]
    fn basalt_five_second_columns_follow_its_live_gauges_not_request_end_counters() {
        // Observed on a live Basalt 0.7.3: generation_tokens_total stays flat for a whole request
        // and jumps by its full output when the request ends, while the decode gauge reads ~180.
        let basalt = |prompt: f64, generated: f64, running: f64, live: f64| Counter {
            harness: "Basalt".into(), endpoint: "127.0.0.1:8060".into(), active: Some(running),
            prompt_total: Some(prompt), generated_total: Some(generated), native_tps: Some(live),
            ..Counter::default()
        };
        let mut baseline = Baseline::new();
        baseline.commit(0.0, &[basalt(0.0, 0.0, 0.0, 0.0)]);
        baseline.commit(1.0, &[basalt(0.0, 0.0, 1.0, 0.0)]); // prefill
        for _ in 0..6 {
            let row = &baseline.rates(1.0, &[basalt(0.0, 0.0, 1.0, 180.0)])[0];
            assert_eq!(row.output_tps, Some(180.0), "decoding reads the gauge, not a flat counter's zero");
            baseline.commit(1.0, &[basalt(0.0, 0.0, 1.0, 180.0)]);
        }
        // the request ends: both counters jump at once, the gauge falls to idle
        let row = &baseline.rates(1.0, &[basalt(5000.0, 1200.0, 0.0, 0.0)])[0];
        assert_eq!(row.output_tps, Some(0.0), "no post-request spike");
        assert_eq!(row.prompt_tps, None, "no live input rate exists, and the 5000-token jump is not one");
        assert_eq!(row.prompt_5m_tps, Some(625.0), "the 5-minute input average still uses the counter");
        // the counters still feed the long windows: 1200 tokens over the 8 s watched so far
        assert_eq!(row.output_1m_tps, Some(150.0));
        // the busy 5 s windows saw the live 180
        assert_eq!((row.output_min_tps, row.output_max_tps), (Some(180.0), Some(180.0)));
        // other harnesses still compute their 5 s rate from counters, gauge as fallback only
        let mut vllm = basalt(0.0, 0.0, 1.0, 999.0);
        vllm.harness = "vLLM".into();
        let mut b = Baseline::new();
        b.commit(0.0, &[vllm.clone()]);
        vllm.generated_total = Some(100.0);
        assert_eq!(b.rates(1.0, &[vllm])[0].output_tps, Some(100.0));
    }

    #[test]
    fn discovers_basalt_front_end_but_not_its_engine() {
        let front = Process { pid: 7, args: basalt_front(8060, Some("/keys/basalt.key")) };
        let engine = process(&["/opt/basalt-v0.7.3/bin/basalt", "--serve", "--model", "/models/q.basalt", "--gpu", "0"]);
        let generic = process(&["python", "-m", "serve.server", "--port", "9000"]);
        let found = discover(&[front, engine, generic]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].harness, "Basalt");
        assert_eq!(found[0].endpoint, "127.0.0.1:8060");
        assert_eq!(found[0].model.as_deref(), Some("qwen4-35b-a3b"), "--alias wins over the weights path");
        assert_eq!(found[0].api_key_file.as_deref(), Some("/keys/basalt.key"));
        // default port when --port is absent
        let bare = discover(&[process(&["python", "-m", "serve.server", "--engine-bin", "/x/basalt"])]);
        assert_eq!(bare[0].endpoint, "127.0.0.1:8080");
    }

    #[test]
    fn models_come_from_the_command_line_when_metrics_have_none() {
        let model = |args: &[&str]| discover(&[process(args)])[0].model.clone();
        assert_eq!(model(&["vllm", "serve", "/models/Qwen3-8B/", "--port", "8001"]).as_deref(), Some("Qwen3-8B"));
        assert_eq!(model(&["vllm", "serve", "Qwen/Qwen3-8B"]).as_deref(), Some("Qwen/Qwen3-8B"), "hub ids stay whole");
        assert_eq!(model(&["vllm", "serve", "m", "--served-model-name", "chat"]).as_deref(), Some("chat"));
        assert_eq!(model(&["llama-server", "-m", "/w/llama-3-8b.Q4_K_M.gguf"]).as_deref(), Some("llama-3-8b.Q4_K_M"));
        assert_eq!(model(&["python", "-m", "sglang.launch_server", "--model-path", "/m/x"]).as_deref(), Some("x"));
        // python's own -m names a module, never a model
        assert_eq!(model(&["python", "-m", "vllm.entrypoints.openai.api_server"]), None);
        assert_eq!(model(&["ollama", "serve"]), None);
    }

    #[test]
    fn parses_basalt_metrics_labels_and_groups_by_upstream() {
        let text = "basalt_generation_tokens_total{model_name=\"qwen4-35b-a3b\"} 1607562\n\
                    basalt_prompt_tokens_total{model_name=\"qwen4-35b-a3b\"} 176146192\n\
                    basalt_requests_running{model_name=\"qwen4-35b-a3b\"} 2\n\
                    basalt_requests_waiting{model_name=\"qwen4-35b-a3b\"} 1\n\
                    basalt_decode_tokens_per_second{model_name=\"qwen4-35b-a3b\"} 47.5\n\
                    basalt_max_context_tokens{model_name=\"other\"} 1048576\n";
        let m = parse_metrics(text);
        assert_eq!((m.generated_total, m.prompt_total), (Some(1607562.0), Some(176146192.0)));
        assert_eq!((m.active, m.queued, m.native_tps), (Some(2.0), Some(1.0), Some(47.5)));
        assert_eq!(m.models, ["qwen4-35b-a3b"], "only token/request metrics name models");
        assert_eq!(m.family, Some("Basalt"));

        let routed = "vllm:generation_tokens_total{engine=\"0\",model_name=\"swift\",spark_upstream=\"127.0.0.1:8070\"} 10\n\
                      basalt_generation_tokens_total{model_name=\"q\",spark_upstream=\"198.51.100.4:8060\"} 20\n\
                      spark_shim_upstream_inflight{spark_upstream=\"198.51.100.4:8060\"} 3\n\
                      vllm:generation_tokens_total{model_name=\"unrouted\"} 99\n";
        let groups = parse_metrics_by(routed, "spark_upstream");
        assert_eq!(groups.len(), 2);
        assert_eq!(groups["127.0.0.1:8070"].generated_total, Some(10.0));
        assert_eq!(groups["127.0.0.1:8070"].family, Some("vLLM"));
        assert_eq!(groups["198.51.100.4:8060"].generated_total, Some(20.0));
        assert_eq!(groups["198.51.100.4:8060"].family, Some("Basalt"));
    }

    #[test]
    fn label_values_unescape_and_never_match_inside_another_value() {
        let line = r#"m{a="x,model_name=\"fake\"",model_name="real \"one\"",b="z"} 1"#;
        assert_eq!(label_value(line, "model_name").as_deref(), Some("real \"one\""));
        assert_eq!(label_value(line, "b").as_deref(), Some("z"));
        assert_eq!(label_value(line, "missing"), None);
        assert_eq!(label_value("m 1", "model_name"), None);
        assert_eq!(label_value(r#"m{a="unterminated} 1"#, "a"), None);
    }

    #[test]
    fn api_key_lines_reject_header_injection() {
        assert_eq!(api_key_line("  abc123  \nsecond line").as_deref(), Some("abc123"));
        assert_eq!(api_key_line("\n"), None);
        assert_eq!(api_key_line("ab\rX-Evil: 1"), None);
        assert_eq!(api_key_line(""), None);
    }

    /// Serve /metrics once and report the Authorization header the scrape carried.
    fn one_scrape_auth(listener: std::net::TcpListener) -> std::thread::JoinHandle<Option<String>> {
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut chunk = [0u8; 512];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = stream.read(&mut chunk).unwrap();
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..n]);
            }
            let auth = String::from_utf8_lossy(&request)
                .lines()
                .find_map(|l| l.strip_prefix("Authorization: ").map(str::to_string));
            let body = "basalt_generation_tokens_total{model_name=\"qwen4-35b-a3b\"} 77\n";
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            auth
        })
    }

    #[test]
    fn scrape_sends_an_owned_key_and_reads_the_model_label() {
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("basalt.key");
        std::fs::write(&key, "test-key-123\n").unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = one_scrape_auth(listener);
        // our own pid: a process this user owns, naming a key file this user owns
        let me = Process { pid: std::process::id(), args: basalt_front(port, Some(key.to_str().unwrap())) };
        let found = sample(&[me]);
        assert_eq!(server.join().unwrap().as_deref(), Some("Bearer test-key-123"));
        assert_eq!(found[0].generated_total, Some(77.0));
        assert_eq!(found[0].model.as_deref(), Some("qwen4-35b-a3b"));
    }

    #[test]
    fn scrape_withholds_the_key_from_a_process_owned_by_someone_else() {
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("basalt.key");
        std::fs::write(&key, "test-key-123\n").unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = one_scrape_auth(listener);
        // pid 1 belongs to root: a look-alike naming our key file must not receive it
        let impostor = Process { pid: 1, args: basalt_front(port, Some(key.to_str().unwrap())) };
        sample(&[impostor]);
        assert_eq!(server.join().unwrap(), None);
    }
}
