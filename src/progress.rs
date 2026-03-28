// progress.rs — thread-safe progress bar with ETA and MB/s

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

/// Shared progress state — safe to clone and send across rayon threads.
#[derive(Clone)]
pub struct Progress {
    inner: Arc<Inner>,
}

struct Inner {
    done:  AtomicU64,
    found: AtomicU64,
    total: u64,
    start: Instant,
}

impl Progress {
    pub fn new(total: u64) -> Self {
        Self {
            inner: Arc::new(Inner {
                done:  AtomicU64::new(0),
                found: AtomicU64::new(0),
                total,
                start: Instant::now(),
            }),
        }
    }

    /// Add `n` bytes to the processed count.
    #[inline]
    pub fn add_bytes(&self, n: u64) {
        self.inner.done.fetch_add(n, Ordering::Relaxed);
    }

    /// Increment the found-files counter.
    #[inline]
    pub fn add_found(&self, n: u64) {
        self.inner.found.fetch_add(n, Ordering::Relaxed);
    }

    /// Print the current progress line (overwrites with \r).
    pub fn print(&self, label: &str) {
        let done    = self.inner.done.load(Ordering::Relaxed);
        let found   = self.inner.found.load(Ordering::Relaxed);
        let total   = self.inner.total;
        let elapsed = self.inner.start.elapsed().as_secs_f64();

        let pct  = if total > 0 { done as f64 / total as f64 * 100.0 } else { 0.0 };
        let rate = if elapsed > 0.0 { done as f64 / elapsed / 1_048_576.0 } else { 0.0 };
        let eta  = if rate > 0.0 && done < total {
            fmt_duration(((total - done) as f64 / 1_048_576.0 / rate) as u64)
        } else {
            "--:--".into()
        };

        eprint!(
            "\r  {label} {pct:5.1}%  ETA {eta}  elapsed {}  {rate:.1} MB/s  found {found}   ",
            fmt_duration(elapsed as u64),
        );
    }

    pub fn finish(&self, label: &str) {
        let found   = self.inner.found.load(Ordering::Relaxed);
        let elapsed = self.inner.start.elapsed().as_secs_f64();
        let total   = self.inner.total;
        let rate    = if elapsed > 0.0 { total as f64 / elapsed / 1_048_576.0 } else { 0.0 };
        eprintln!(
            "\r  {label} 100.0%  elapsed {}  {rate:.1} MB/s  found {found}               ",
            fmt_duration(elapsed as u64),
        );
    }

    pub fn elapsed_secs(&self) -> f64 {
        self.inner.start.elapsed().as_secs_f64()
    }
}

fn fmt_duration(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{h}h {m:02}m {s:02}s")
    } else if m > 0 {
        format!("{m}m {s:02}s")
    } else {
        format!("{s}s")
    }
}
