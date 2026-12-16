//! The primitives the server's parts count with: a [`Counter`], the
//! sample types a family of `/metrics` is made of, the histograms of the
//! OTLP export, the caches' figures and the library request's stages.
//!
//! Kept apart from `spoolframe_server::metrics`, which reads the families from the
//! server's parts, so that a part can count without naming the server
//! that scrapes it. `metrics` re-exports what is still named by its old
//! paths.

pub mod caches;
pub mod histogram;
pub mod stage;

use std::sync::atomic::{AtomicU64, Ordering};

pub use histogram::Histograms;

/// A count that only goes up.
#[derive(Debug, Default)]
pub struct Counter(AtomicU64);

impl Counter {
    pub fn inc(&self) {
        self.add(1);
    }

    pub fn add(&self, n: u64) {
        self.0.fetch_add(n, Ordering::Relaxed);
    }

    pub fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// What a family's samples are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Only goes up (until the server restarts).
    Counter,
    /// Goes up and down.
    Gauge,
    Histogram,
}

/// One metric, by its Prometheus name, with all its labelled samples.
#[derive(Debug, Clone, PartialEq)]
pub struct Family {
    pub name: &'static str,
    pub help: &'static str,
    pub kind: Kind,
    pub samples: Vec<Sample>,
}

impl Family {
    /// A family with one sample and no labels.
    pub fn single(name: &'static str, help: &'static str, kind: Kind, value: f64) -> Self {
        Self {
            name,
            help,
            kind,
            samples: vec![Sample::labelled(&[], value)],
        }
    }

    /// The value of the sample with exactly `labels`, if it is a number.
    pub fn value(&self, labels: &[(&str, &str)]) -> Option<f64> {
        self.samples
            .iter()
            .find(|s| {
                s.labels.len() == labels.len()
                    && labels
                        .iter()
                        .all(|(k, v)| s.labels.iter().any(|(sk, sv)| sk == k && sv == v))
            })
            .and_then(|s| match s.value {
                Value::Number(v) => Some(v),
                Value::Histogram(_) => None,
            })
    }

    /// Every number sample added up.
    pub fn total(&self) -> f64 {
        self.samples
            .iter()
            .map(|s| match s.value {
                Value::Number(v) => v,
                Value::Histogram(_) => 0.0,
            })
            .sum()
    }
}

/// One series of a family.
#[derive(Debug, Clone, PartialEq)]
pub struct Sample {
    pub labels: Vec<(&'static str, String)>,
    pub value: Value,
}

impl Sample {
    pub fn labelled(labels: &[(&'static str, &str)], value: f64) -> Self {
        Self {
            labels: labels.iter().map(|(k, v)| (*k, (*v).to_owned())).collect(),
            value: Value::Number(value),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Number(f64),
    Histogram(HistogramValue),
}

/// A histogram as Prometheus has it: cumulative counts at or under each
/// upper bound (`le`), the `+Inf` bucket being `count`.
#[derive(Debug, Clone, PartialEq)]
pub struct HistogramValue {
    pub buckets: Vec<(f64, u64)>,
    pub count: u64,
    pub sum: f64,
}

/// Unix milliseconds now.
pub fn unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}
