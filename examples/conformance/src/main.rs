//! A workload whose CPU profile is known, to score a sampler and unwinder.
//!
//! Three named threads burn CPU in known places and measure it with their own
//! thread CPU clock, which is the truth a profile is scored against:
//!
//! | Thread      | Leaf                    | Share | Reached through                   |
//! |-------------|-------------------------|-------|-----------------------------------|
//! | `conf-rust` | `conf_rust_hot`         | 60%   | Rust                              |
//! | `conf-rust` | `conf_rust_warm`        | 30%   | Rust; mostly in `conf_frameless_leaf`, which keeps no frame record |
//! | `conf-rust` | `conf_deep_leaf`        | 10%   | 101 frames of `conf_deep_recurse` |
//! | `conf-libc` | `conf_libc_cmp`         | all   | libc `qsort`, a callback          |
//! | `conf-cpp`  | `conf::detail::cpp_spin`| all   | C++ virtual call, class template  |
//!
//! Usage: `otelprofile-conformance <otelprofile|pprof|none> <seconds> <out-dir>`
//!
//! - `otelprofile` sends CPU profiles to `OTEL_EXPORTER_OTLP_ENDPOINT`
//!   with service name `$CONF_SERVICE` (default `conformance`).
//! - `pprof` profiles with pprof-rs and writes `pprof.jsonl`.
//! - `none` only runs, for an external sampler; it prints its pid first.
//!
//! Every mode writes `truth.json`.

use std::hint::black_box;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Deep, but with the frames above and below, under both profilers'
/// 128-address limit: past it they keep the leaf end and drop the root.
const DEEP_FRAMES: u32 = 100;

unsafe extern "C" {
    fn conf_cpp_run(budget_ns: u64) -> u64;
}

static STOP: AtomicBool = AtomicBool::new(false);

fn thread_cpu_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: a valid out pointer.
    unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

/// Spins until `budget_ns` of thread CPU has passed. Inlined, so the spin is
/// attributed to the function that calls it.
#[inline(always)]
fn spin(budget_ns: u64) -> u64 {
    let start = thread_cpu_ns();
    let mut x = 1u64;
    while thread_cpu_ns() - start < budget_ns {
        for _ in 0..2000 {
            x = black_box(x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1));
        }
    }
    x
}

#[inline(never)]
fn conf_rust_hot(budget_ns: u64) -> u64 {
    spin(budget_ns)
}

/// Makes no calls, so an optimized build keeps no frame record for it: its
/// caller is only in the link register while it runs.
#[inline(never)]
fn conf_frameless_leaf(rounds: u64) -> u64 {
    let mut x = 1u64;
    for _ in 0..rounds {
        x = black_box(x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1));
    }
    x
}

#[inline(never)]
fn conf_rust_warm(budget_ns: u64) -> u64 {
    let start = thread_cpu_ns();
    let mut x = 0;
    while thread_cpu_ns() - start < budget_ns {
        x ^= conf_frameless_leaf(black_box(20_000));
    }
    x
}

#[inline(never)]
fn conf_deep_leaf(budget_ns: u64) -> u64 {
    spin(budget_ns)
}

#[inline(never)]
fn conf_deep_recurse(depth: u32, budget_ns: u64) -> u64 {
    let r = if depth == 0 {
        conf_deep_leaf(budget_ns)
    } else {
        conf_deep_recurse(black_box(depth - 1), budget_ns)
    };
    black_box(r).wrapping_add(1)
}

/// Thread CPU spent in each leaf, measured around each call.
#[derive(Default)]
struct Truth(Vec<(&'static str, &'static str, u64)>);

impl Truth {
    fn add(&mut self, thread: &'static str, leaf: &'static str, ns: u64) {
        match self
            .0
            .iter_mut()
            .find(|(t, l, _)| *t == thread && *l == leaf)
        {
            Some(entry) => entry.2 += ns,
            None => self.0.push((thread, leaf, ns)),
        }
    }
}

fn timed(truth: &mut Truth, thread: &'static str, leaf: &'static str, f: impl FnOnce() -> u64) {
    let start = thread_cpu_ns();
    black_box(f());
    truth.add(thread, leaf, thread_cpu_ns() - start);
}

#[inline(never)]
fn conf_rust_thread() -> Truth {
    let mut truth = Truth::default();
    while !STOP.load(Ordering::Relaxed) {
        timed(&mut truth, "conf-rust", "conf_rust_hot", || {
            conf_rust_hot(6_000_000)
        });
        timed(&mut truth, "conf-rust", "conf_rust_warm", || {
            conf_rust_warm(3_000_000)
        });
        timed(&mut truth, "conf-rust", "conf_deep_leaf", || {
            conf_deep_recurse(DEEP_FRAMES, 1_000_000)
        });
    }
    truth
}

#[inline(never)]
extern "C" fn conf_libc_cmp(a: *const libc::c_void, b: *const libc::c_void) -> libc::c_int {
    // SAFETY: qsort passes pointers into the u64 slice being sorted.
    let (a, b) = unsafe { (*(a as *const u64), *(b as *const u64)) };
    let mut x = a;
    for _ in 0..400 {
        x = black_box(x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1));
    }
    black_box(x);
    a.cmp(&b) as libc::c_int
}

#[inline(never)]
fn conf_libc_sort(values: &mut [u64]) {
    // SAFETY: sorts `values` in place with a comparator for u64.
    unsafe {
        libc::qsort(
            values.as_mut_ptr().cast(),
            values.len(),
            std::mem::size_of::<u64>(),
            Some(conf_libc_cmp),
        )
    };
}

#[inline(never)]
fn conf_libc_thread() -> Truth {
    let mut truth = Truth::default();
    let mut seed = 1u64;
    let mut values = vec![0u64; 2048];
    while !STOP.load(Ordering::Relaxed) {
        for v in values.iter_mut() {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            *v = seed >> 11;
        }
        timed(&mut truth, "conf-libc", "conf_libc_cmp", || {
            conf_libc_sort(&mut values);
            values[0]
        });
    }
    truth
}

#[inline(never)]
fn conf_cpp_thread() -> Truth {
    let mut truth = Truth::default();
    while !STOP.load(Ordering::Relaxed) {
        timed(&mut truth, "conf-cpp", "conf::detail::cpp_spin", || {
            // SAFETY: a plain C ABI function with no preconditions.
            unsafe { conf_cpp_run(5_000_000) }
        });
    }
    truth
}

fn spawn(name: &str, body: fn() -> Truth) -> std::thread::JoinHandle<Truth> {
    std::thread::Builder::new()
        .name(name.to_string())
        .spawn(body)
        .expect("spawn")
}

fn run(seconds: u64) -> (Truth, Duration) {
    let started = Instant::now();
    let threads = [
        spawn("conf-rust", conf_rust_thread),
        spawn("conf-libc", conf_libc_thread),
        spawn("conf-cpp", conf_cpp_thread),
    ];
    std::thread::sleep(Duration::from_secs(seconds));
    STOP.store(true, Ordering::Relaxed);
    let mut truth = Truth::default();
    for handle in threads {
        for (thread, leaf, ns) in handle.join().expect("join").0 {
            truth.add(thread, leaf, ns);
        }
    }
    (truth, started.elapsed())
}

fn write_truth(dir: &std::path::Path, truth: &Truth, wall: Duration) {
    let leaves: Vec<_> = truth
        .0
        .iter()
        .map(|(thread, leaf, ns)| serde_json::json!({"thread": thread, "leaf": leaf, "cpu_ns": ns}))
        .collect();
    let body = serde_json::json!({"wall_ns": wall.as_nanos() as u64, "leaves": leaves});
    std::fs::write(dir.join("truth.json"), body.to_string()).expect("write truth.json");
}

/// pprof-rs stacks, root first, one JSON line per stack and thread.
fn write_pprof(dir: &std::path::Path, report: &pprof::Report) {
    let mut out = std::fs::File::create(dir.join("pprof.jsonl")).expect("create pprof.jsonl");
    let period_ns = 1_000_000_000 / 100;
    for (frames, count) in &report.data {
        let mut stack: Vec<String> = frames
            .frames
            .iter()
            .flat_map(|symbols| symbols.iter().map(|s| s.name()))
            .collect();
        stack.reverse();
        let line = serde_json::json!({
            "thread": frames.thread_name,
            "stack": stack,
            "value_ns": *count as u64 * period_ns,
        });
        writeln!(out, "{line}").expect("write pprof.jsonl");
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let [_, mode, seconds, dir] = args.as_slice() else {
        eprintln!("usage: otelprofile-conformance <otelprofile|pprof|none> <seconds> <out-dir>");
        std::process::exit(2);
    };
    let seconds: u64 = seconds.parse().expect("seconds");
    let dir = std::path::Path::new(dir);
    std::fs::create_dir_all(dir).expect("create out-dir");

    match mode.as_str() {
        "otelprofile" => {
            let profiler = otelprofile::start(otelprofile::Config {
                service_name: std::env::var("CONF_SERVICE").unwrap_or("conformance".into()),
                profile_types: vec![otelprofile::ProfileType::Cpu],
                interval: Duration::from_secs(5),
                ..Default::default()
            })
            .expect("start otelprofile");
            let (truth, wall) = run(seconds);
            drop(profiler);
            write_truth(dir, &truth, wall);
        }
        "pprof" => {
            let guard = pprof::ProfilerGuardBuilder::default()
                .frequency(100)
                .blocklist(&["libc", "libgcc", "pthread", "vdso"])
                .build()
                .expect("start pprof");
            let (truth, wall) = run(seconds);
            let report = guard.report().build().expect("pprof report");
            write_pprof(dir, &report);
            write_truth(dir, &truth, wall);
        }
        "none" => {
            println!("{}", std::process::id());
            std::io::stdout().flush().expect("flush");
            let (truth, wall) = run(seconds);
            write_truth(dir, &truth, wall);
        }
        other => {
            eprintln!("unknown mode {other}");
            std::process::exit(2);
        }
    }
}
