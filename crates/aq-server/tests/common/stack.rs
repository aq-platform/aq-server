//! Runtime worker stacks of the production size, for load tests whose server
//! tasks must not need more (task 53ef2c08: aq-server aborted with stack
//! overflows on Tokio worker threads until `RUST_MIN_STACK` was raised).
#![allow(dead_code)]

use std::sync::{Arc, Mutex};

/// Rust's default spawned-thread stack. aq-server builds its runtime with
/// `#[tokio::main]`, which sets no worker stack size, so production workers
/// get this unless `RUST_MIN_STACK` overrides it.
pub const DEFAULT: usize = 2 * 1024 * 1024;

/// A multi-thread runtime whose worker and blocking threads have exactly
/// [`DEFAULT`] bytes of stack, set explicitly so an inherited
/// `RUST_MIN_STACK` cannot hide an overflow. Each thread records its
/// [`resident_stack_bytes`] in `peaks` when it stops.
pub fn default_runtime(workers: usize, peaks: Arc<Mutex<Vec<u64>>>) -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .thread_stack_size(DEFAULT)
        .on_thread_stop(move || {
            if let Some(bytes) = resident_stack_bytes() {
                peaks.lock().unwrap().push(bytes);
            }
        })
        .enable_all()
        .build()
        .expect("default-stack runtime")
}

/// Resident bytes of the mapping that holds the calling thread's stack: an
/// upper bound of the most stack the thread has touched, because a new
/// thread's stack pages become resident only when first used. Linux only.
pub fn resident_stack_bytes() -> Option<u64> {
    let marker = 0u8;
    let here = std::hint::black_box(&marker) as *const u8 as u64;
    let smaps = std::fs::read_to_string("/proc/thread-self/smaps").ok()?;
    let mut inside = false;
    for line in smaps.lines() {
        let first = line.split_whitespace().next().unwrap_or_default();
        if let Some((start, end)) = first.split_once('-')
            && let (Ok(start), Ok(end)) =
                (u64::from_str_radix(start, 16), u64::from_str_radix(end, 16))
        {
            inside = start <= here && here < end;
        } else if inside && let Some(rss) = line.strip_prefix("Rss:") {
            let kib: u64 = rss.trim().trim_end_matches("kB").trim().parse().ok()?;
            return Some(kib * 1024);
        }
    }
    None
}
