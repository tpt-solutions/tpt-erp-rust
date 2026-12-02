//! A small in-process Prometheus recorder for the `metrics` facade.
//!
//! It implements the `metrics::Recorder` trait directly and renders the Prometheus text
//! exposition format. It supports counters, gauges and histograms (fixed buckets), which is
//! all the workspace uses. It exists so the observability stack does not depend on
//! `metrics-exporter-prometheus`, whose `storage` feature pulls in `sketches-ddsketch`
//! (Apache-2.0 only).

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use metrics::{
    Counter, CounterFn, Gauge, GaugeFn, Histogram, HistogramFn, Key, KeyName, Metadata, Recorder,
    SharedString, Unit,
};

/// Upper bounds (inclusive) of the histogram buckets, in the metric's own unit. The final
/// `+Inf` bucket is implied and always rendered.
pub(crate) const HISTOGRAM_BUCKETS: [f64; 11] = [
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

#[derive(Default)]
struct CounterCell(AtomicU64);

impl CounterFn for CounterCell {
    fn increment(&self, value: u64) {
        self.0.fetch_add(value, Ordering::Relaxed);
    }
    fn absolute(&self, value: u64) {
        self.0.store(value, Ordering::Relaxed);
    }
}

/// A gauge stores an `f64` as its bit pattern so updates are lock-free.
#[derive(Default)]
struct GaugeCell(AtomicU64);

impl GaugeCell {
    fn update(&self, f: impl Fn(f64) -> f64) {
        let mut current = self.0.load(Ordering::Relaxed);
        loop {
            let next = f(f64::from_bits(current)).to_bits();
            match self
                .0
                .compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => return,
                Err(actual) => current = actual,
            }
        }
    }

    fn get(&self) -> f64 {
        f64::from_bits(self.0.load(Ordering::Relaxed))
    }
}

impl GaugeFn for GaugeCell {
    fn increment(&self, value: f64) {
        self.update(|v| v + value);
    }
    fn decrement(&self, value: f64) {
        self.update(|v| v - value);
    }
    fn set(&self, value: f64) {
        self.update(|_| value);
    }
}

#[derive(Default)]
struct HistogramState {
    /// Observations that fell at or below each bucket bound (not cumulative yet).
    buckets: [u64; HISTOGRAM_BUCKETS.len()],
    /// Every observation, including those above the last bound.
    count: u64,
    sum: f64,
}

#[derive(Default)]
struct HistogramCell(Mutex<HistogramState>);

impl HistogramFn for HistogramCell {
    fn record(&self, value: f64) {
        let mut state = lock(&self.0);
        state.count += 1;
        state.sum += value;
        if let Some(i) = HISTOGRAM_BUCKETS.iter().position(|bound| value <= *bound) {
            state.buckets[i] += 1;
        }
    }
}

#[derive(Clone)]
enum Entry {
    Counter(Arc<CounterCell>),
    Gauge(Arc<GaugeCell>),
    Histogram(Arc<HistogramCell>),
}

impl Entry {
    fn kind(&self) -> &'static str {
        match self {
            Entry::Counter(_) => "counter",
            Entry::Gauge(_) => "gauge",
            Entry::Histogram(_) => "histogram",
        }
    }
}

/// Recorder state: one entry per (name, labels) key. Clone-shared between the global
/// recorder and the render path.
#[derive(Default)]
pub(crate) struct Registry {
    entries: Mutex<HashMap<Key, Entry>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // A poisoned metrics lock only means a recording thread panicked; the data is still valid.
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Registry {
    /// Look up `key`, creating it with `make` if absent. A key already registered as a
    /// different kind gets a detached cell, so recording never panics and never corrupts
    /// the existing series.
    fn entry(
        &self,
        key: &Key,
        make: impl FnOnce() -> Entry,
        same_kind: fn(&Entry) -> bool,
    ) -> Entry {
        let mut entries = lock(&self.entries);
        let existing = entries.entry(key.clone()).or_insert_with(make).clone();
        if same_kind(&existing) {
            existing
        } else {
            tracing::warn!(
                metric = key.name(),
                "metric re-registered with a different kind"
            );
            // The series already exists with another kind; hand back a detached cell.
            match existing {
                Entry::Counter(_) => Entry::Counter(Arc::default()),
                Entry::Gauge(_) => Entry::Gauge(Arc::default()),
                Entry::Histogram(_) => Entry::Histogram(Arc::default()),
            }
        }
    }

    /// Render every series in the Prometheus text exposition format.
    pub(crate) fn render(&self) -> String {
        let mut rows: Vec<(String, String, Entry)> = lock(&self.entries)
            .iter()
            .map(|(key, entry)| {
                (
                    key.name().to_string(),
                    label_block(key, None),
                    entry.clone(),
                )
            })
            .collect();
        rows.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));

        let mut out = String::new();
        let mut last_name: Option<&str> = None;
        for (name, labels, entry) in &rows {
            if last_name != Some(name.as_str()) {
                let _ = writeln!(out, "# TYPE {name} {}", entry.kind());
                last_name = Some(name.as_str());
            }
            match entry {
                Entry::Counter(c) => {
                    let _ = writeln!(out, "{name}{labels} {}", c.0.load(Ordering::Relaxed));
                }
                Entry::Gauge(g) => {
                    let _ = writeln!(out, "{name}{labels} {}", float(g.get()));
                }
                Entry::Histogram(h) => {
                    let state = lock(&h.0);
                    let mut cumulative = 0u64;
                    for (bound, n) in HISTOGRAM_BUCKETS.iter().zip(state.buckets.iter()) {
                        cumulative += n;
                        let le = label_block_with(labels, "le", &float(*bound));
                        let _ = writeln!(out, "{name}_bucket{le} {cumulative}");
                    }
                    let inf = label_block_with(labels, "le", "+Inf");
                    let _ = writeln!(out, "{name}_bucket{inf} {}", state.count);
                    let _ = writeln!(out, "{name}_sum{labels} {}", float(state.sum));
                    let _ = writeln!(out, "{name}_count{labels} {}", state.count);
                }
            }
        }
        out
    }
}

impl Recorder for Registry {
    fn describe_counter(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
    fn describe_gauge(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
    fn describe_histogram(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}

    fn register_counter(&self, key: &Key, _: &Metadata<'_>) -> Counter {
        match self.entry(
            key,
            || Entry::Counter(Arc::default()),
            |e| matches!(e, Entry::Counter(_)),
        ) {
            Entry::Counter(c) => Counter::from_arc(c),
            _ => unreachable!("entry() returns the requested kind"),
        }
    }

    fn register_gauge(&self, key: &Key, _: &Metadata<'_>) -> Gauge {
        match self.entry(
            key,
            || Entry::Gauge(Arc::default()),
            |e| matches!(e, Entry::Gauge(_)),
        ) {
            Entry::Gauge(g) => Gauge::from_arc(g),
            _ => unreachable!("entry() returns the requested kind"),
        }
    }

    fn register_histogram(&self, key: &Key, _: &Metadata<'_>) -> Histogram {
        match self.entry(
            key,
            || Entry::Histogram(Arc::default()),
            |e| matches!(e, Entry::Histogram(_)),
        ) {
            Entry::Histogram(h) => Histogram::from_arc(h),
            _ => unreachable!("entry() returns the requested kind"),
        }
    }
}

/// `{k="v",…}`, or the empty string for an unlabelled series.
fn label_block(key: &Key, extra: Option<(&str, &str)>) -> String {
    let mut parts: Vec<String> = key
        .labels()
        .map(|l| format!("{}=\"{}\"", l.key(), escape(l.value())))
        .collect();
    if let Some((k, v)) = extra {
        parts.push(format!("{k}=\"{}\"", escape(v)));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!("{{{}}}", parts.join(","))
    }
}

/// Add one `key="value"` pair to an existing `{…}` label block.
fn label_block_with(block: &str, key: &str, value: &str) -> String {
    let pair = format!("{key}=\"{}\"", escape(value));
    if block.is_empty() {
        format!("{{{pair}}}")
    } else {
        format!("{},{pair}}}", &block[..block.len() - 1])
    }
}

fn escape(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    for c in v.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            c => out.push(c),
        }
    }
    out
}

/// Prometheus spells non-finite values `NaN`, `+Inf` and `-Inf`.
fn float(v: f64) -> String {
    if v.is_nan() {
        "NaN".into()
    } else if v == f64::INFINITY {
        "+Inf".into()
    } else if v == f64::NEG_INFINITY {
        "-Inf".into()
    } else {
        v.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(name: &'static str, labels: &[(&'static str, &'static str)]) -> Key {
        Key::from_parts(
            name,
            labels
                .iter()
                .map(|(k, v)| metrics::Label::new(*k, *v))
                .collect::<Vec<_>>(),
        )
    }

    fn meta() -> Metadata<'static> {
        Metadata::new(module_path!(), metrics::Level::INFO, None)
    }

    #[test]
    fn counters_gauges_and_histograms_render() {
        let r = Registry::default();
        r.register_counter(&key("tpt_requests_total", &[("route", "/a")]), &meta())
            .increment(3);
        r.register_gauge(&key("tpt_queue_depth", &[]), &meta())
            .set(2.5);
        let h = r.register_histogram(&key("tpt_latency_seconds", &[]), &meta());
        h.record(0.004);
        h.record(3.0);
        h.record(30.0);

        let text = r.render();
        assert!(text.contains("# TYPE tpt_requests_total counter\n"));
        assert!(text.contains("tpt_requests_total{route=\"/a\"} 3\n"));
        assert!(text.contains("# TYPE tpt_queue_depth gauge\ntpt_queue_depth 2.5\n"));
        assert!(text.contains("tpt_latency_seconds_bucket{le=\"0.005\"} 1\n"));
        assert!(text.contains("tpt_latency_seconds_bucket{le=\"2.5\"} 1\n"));
        assert!(text.contains("tpt_latency_seconds_bucket{le=\"5\"} 2\n"));
        assert!(text.contains("tpt_latency_seconds_bucket{le=\"+Inf\"} 3\n"));
        assert!(text.contains("tpt_latency_seconds_count 3\n"));
    }

    #[test]
    fn same_key_returns_the_same_series() {
        let r = Registry::default();
        r.register_counter(&key("c", &[]), &meta()).increment(1);
        r.register_counter(&key("c", &[]), &meta()).increment(2);
        assert!(r.render().contains("c 3\n"));
    }

    #[test]
    fn label_values_are_escaped() {
        let r = Registry::default();
        r.register_counter(&key("c", &[("v", "a\"b\\c\nd")]), &meta())
            .increment(1);
        assert!(r.render().contains(r#"c{v="a\"b\\c\nd"} 1"#));
    }
}
