// SPDX-License-Identifier: Elastic-2.0
//! Minimal Prometheus text-format metrics.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

#[derive(Debug, Default)]
pub struct Metrics {
    reads: AtomicU64,
    writes: AtomicU64,
    latency_us: AtomicU64,
    completed: AtomicU64,
    errors: Mutex<BTreeMap<String, u64>>,
}

impl Metrics {
    pub fn record(&self, write: bool, elapsed: Duration, error_code: Option<&str>) {
        if write {
            self.writes.fetch_add(1, Ordering::Relaxed);
        } else {
            self.reads.fetch_add(1, Ordering::Relaxed);
        }
        self.latency_us.fetch_add(
            u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
        self.completed.fetch_add(1, Ordering::Relaxed);
        if let Some(code) = error_code {
            if let Ok(mut m) = self.errors.lock() {
                *m.entry(code.to_string()).or_insert(0) += 1;
            }
        }
    }

    /// The counters as JSON (for the admin console).
    pub fn snapshot(&self) -> serde_json::Value {
        let completed = self.completed.load(Ordering::Relaxed);
        let latency_us = self.latency_us.load(Ordering::Relaxed);
        let errors: BTreeMap<String, u64> =
            self.errors.lock().map(|m| m.clone()).unwrap_or_default();
        serde_json::json!({
            "reads": self.reads.load(Ordering::Relaxed),
            "writes": self.writes.load(Ordering::Relaxed),
            "completed": completed,
            "errors": errors,
            "avg_latency_ms": if completed == 0 { 0.0 } else { latency_us as f64 / completed as f64 / 1000.0 },
        })
    }

    pub fn render(&self) -> String {
        let mut s = String::new();
        s.push_str("# TYPE bamboo_requests_total counter\n");
        s.push_str(&format!(
            "bamboo_requests_total{{kind=\"read\"}} {}\n",
            self.reads.load(Ordering::Relaxed)
        ));
        s.push_str(&format!(
            "bamboo_requests_total{{kind=\"write\"}} {}\n",
            self.writes.load(Ordering::Relaxed)
        ));
        s.push_str("# TYPE bamboo_request_errors_total counter\n");
        if let Ok(m) = self.errors.lock() {
            for (code, n) in m.iter() {
                s.push_str(&format!(
                    "bamboo_request_errors_total{{code=\"{code}\"}} {n}\n"
                ));
            }
        }
        s.push_str("# TYPE bamboo_request_duration_seconds summary\n");
        s.push_str(&format!(
            "bamboo_request_duration_seconds_sum {:.6}\n",
            self.latency_us.load(Ordering::Relaxed) as f64 / 1e6
        ));
        s.push_str(&format!(
            "bamboo_request_duration_seconds_count {}\n",
            self.completed.load(Ordering::Relaxed)
        ));
        s
    }
}
