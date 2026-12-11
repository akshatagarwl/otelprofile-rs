//! In-process CPU sampling at 100 Hz with our own SIGPROF handler, so each
//! sample can carry the span and labels that were active when it was taken.

#[cfg(target_os = "linux")]
mod linux_unwind;
mod ring;
mod signal;

use std::collections::HashMap;
use std::sync::Arc;

use crate::model::{Frame, Kind, Labels, Profile, Sample, SpanLink};
use crate::symbolize::Symbolizer;

pub(crate) const HZ: u32 = 100;
pub(crate) const PERIOD_NANOS: i64 = 1_000_000_000 / HZ as i64;

#[derive(PartialEq, Eq, Hash)]
struct Key {
    addrs: Box<[usize]>,
    blocked: u8,
    thread: Arc<str>,
    link: Option<SpanLink>,
    labels: u32,
}

/// Owns the process's CPU timer while it lives.
pub(crate) struct CpuSampler {
    generation: u64,
    counts: HashMap<Key, i64>,
    threads: HashMap<Vec<u8>, Arc<str>>,
}

impl CpuSampler {
    pub(crate) fn start() -> Result<Self, String> {
        // Free old queued slots; a preempted old producer can still publish later,
        // so drain must also check the generation captured by its handler.
        signal::RING.drain(|_| {});
        signal::RING.take_dropped();
        let generation = signal::start(HZ)?;
        Ok(Self {
            generation,
            counts: HashMap::new(),
            threads: HashMap::new(),
        })
    }

    /// Moves samples from the ring into this window's counts. Call often
    /// enough that the ring (1024 samples) does not fill.
    pub(crate) fn drain(&mut self) {
        let Self {
            generation,
            counts,
            threads,
        } = self;
        signal::RING.drain(|raw| {
            if raw.generation != *generation {
                return;
            }
            let thread = threads
                .entry(raw.thread_name().to_vec())
                .or_insert_with_key(|name| Arc::from(String::from_utf8_lossy(name)))
                .clone();
            let key = Key {
                addrs: raw.addrs().into(),
                blocked: raw.blocked,
                thread,
                link: raw.link,
                labels: raw.labels,
            };
            *counts.entry(key).or_default() += 1;
        });
        if threads.len() > 4096 {
            threads.clear();
        }
    }

    /// The window's `cpu` and `samples` profiles; resets the counts.
    pub(crate) fn collect(
        &mut self,
        symbolizer: &mut Symbolizer,
        labels: &dyn Fn(u32) -> Labels,
        time_unix_nano: u64,
        duration_nano: u64,
    ) -> Vec<Profile> {
        self.drain();
        let dropped = signal::RING.take_dropped();
        if dropped > 0 {
            log::warn!("otelprofile: {dropped} CPU samples dropped (sample buffer full)");
        }
        let mut samples = Vec::with_capacity(self.counts.len());
        for (key, count) in self.counts.drain() {
            let stack: Vec<Frame> = if key.blocked > 0 {
                let name = format!("[{}]", signal::blocked_library(key.blocked - 1));
                vec![Frame {
                    function: symbolizer.intern(&name),
                    file: symbolizer.intern(""),
                    line: 0,
                }]
            } else {
                symbolizer.stack(&key.addrs, true)
            };
            let mut attributes: Vec<(Arc<str>, Arc<str>)> = labels(key.labels).to_vec();
            if !key.thread.is_empty() {
                attributes.push((symbolizer.intern("thread.name"), key.thread.clone()));
            }
            samples.push(Sample {
                stack: stack.into(),
                value: count,
                labels: attributes.into(),
                link: key.link,
            });
        }
        if samples.is_empty() {
            return Vec::new();
        }
        let cpu = samples
            .iter()
            .map(|s| Sample {
                value: s.value * PERIOD_NANOS,
                ..s.clone()
            })
            .collect();
        let profile = |kind, samples| Profile {
            kind,
            time_unix_nano,
            duration_nano,
            period: PERIOD_NANOS,
            samples,
        };
        vec![profile(Kind::Cpu, cpu), profile(Kind::Samples, samples)]
    }
}

impl Drop for CpuSampler {
    fn drop(&mut self) {
        signal::stop();
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    fn thread_cpu() -> Duration {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: valid out pointer.
        unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
        Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
    }

    #[inline(never)]
    fn spin_for_the_cpu_test(budget: Duration) -> u64 {
        let started = Instant::now();
        let mut x = 1u64;
        while started.elapsed() < budget {
            for _ in 0..1_000_000 {
                x = std::hint::black_box(x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1));
            }
        }
        x
    }

    #[test]
    fn delayed_old_producer_cannot_cross_generations() {
        let _sigprof = crate::testing::SIGPROF
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let first = CpuSampler::start().unwrap();
        let old_generation = first.generation;
        let old_link = SpanLink {
            trace_id: [0x51; 16],
            span_id: [0x52; 8],
        };
        let fresh_link = SpanLink {
            trace_id: [0x61; 16],
            span_id: [0x62; 8],
        };
        let (claimed_tx, claimed_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let producer = std::thread::spawn(move || {
            signal::RING.push(|sample| {
                *sample = ring::RawSample::EMPTY;
                sample.generation = old_generation;
                sample.link = Some(old_link);
                sample.depth = 1;
                sample.addrs[0] =
                    delayed_old_producer_cannot_cross_generations as *const () as usize;
                claimed_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            })
        });
        claimed_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        drop(first);
        let mut second = CpuSampler::start().unwrap();
        assert_ne!(second.generation, old_generation);
        signal::RING.push(|sample| {
            *sample = ring::RawSample::EMPTY;
            sample.generation = second.generation;
            sample.link = Some(fresh_link);
            sample.depth = 1;
            sample.addrs[0] = delayed_old_producer_cannot_cross_generations as *const () as usize;
        });
        release_tx.send(()).unwrap();
        producer.join().unwrap();
        let pending = signal::RING.snapshot();
        assert!(
            pending
                .iter()
                .any(|sample| sample.generation == old_generation)
        );
        assert!(
            pending
                .iter()
                .any(|sample| sample.generation == second.generation)
        );
        second.drain();
        assert!(
            !second.counts.keys().any(|key| key.link == Some(old_link)),
            "old producer was charged to new sampler"
        );
        assert_eq!(
            second
                .counts
                .iter()
                .filter(|(key, _)| key.link == Some(fresh_link))
                .map(|(_, count)| count)
                .sum::<i64>(),
            1
        );
    }

    /// The real sampler end to end: CPU burned on a named thread shows up
    /// under that thread, in the burning function, at about the CPU time
    /// the thread really used.
    #[test]
    fn cpu_burned_on_a_thread_is_attributed_to_its_function_and_time() {
        let _sigprof = crate::testing::SIGPROF
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut sampler = CpuSampler::start().unwrap();
        let used = std::thread::Builder::new()
            .name("cpu-test-burner".into())
            .spawn(|| {
                let before = thread_cpu();
                std::hint::black_box(spin_for_the_cpu_test(Duration::from_millis(1500)));
                thread_cpu() - before
            })
            .unwrap()
            .join()
            .unwrap();
        let started = Instant::now();
        let profiles = sampler.collect(&mut Symbolizer::default(), &|_| Arc::from([]), 0, 0);
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "symbolization is too slow"
        );
        let cpu = profiles
            .iter()
            .find(|p| p.kind == Kind::Cpu)
            .expect("a cpu profile");
        let mine: Vec<&Sample> = cpu
            .samples
            .iter()
            .filter(|s| {
                s.labels
                    .iter()
                    .any(|(k, v)| &**k == "thread.name" && &**v == "cpu-test-burner")
            })
            .collect();
        let total: i64 = mine.iter().map(|s| s.value).sum();
        let all_threads: i64 = cpu.samples.iter().map(|s| s.value).sum();
        let ratio = total as f64 / used.as_nanos() as f64;
        eprintln!(
            "CPU attribution: burner {total} ns vs used {used:?} (ratio {ratio:.3}); all threads {all_threads} ns"
        );
        // ITIMER_PROF is charged per scheduler tick, CLOCK_THREAD_CPUTIME_ID
        // exactly; on a VM with steal time the timer reads high (1.33 seen on
        // a GitHub arm64 runner). The bound catches broken sampling, not
        // kernel accounting.
        assert!(
            (0.6..1.5).contains(&ratio),
            "profiled {total} ns vs used {used:?} (ratio {ratio:.2}); all threads {all_threads} ns"
        );
        let in_spin: i64 = mine
            .iter()
            .filter(|s| {
                s.stack
                    .iter()
                    .any(|f| f.function.contains("spin_for_the_cpu_test"))
            })
            .map(|s| s.value)
            .sum();
        // A sample taken in a function prologue loses its caller frame (the
        // unwinder steps from the trampoline past it), so allow some slack.
        assert!(
            in_spin * 10 >= total * 8,
            "only {in_spin} of {total} ns in the spin function"
        );
        let unwound = mine
            .iter()
            .filter(|s| s.stack.len() > 2)
            .map(|s| s.value)
            .sum::<i64>();
        assert!(
            unwound * 10 >= total * 9,
            "only {unwound} of {total} ns have full stacks"
        );
        let leaf_first = mine.iter().all(|s| {
            !s.stack[0].function.contains("thread_start")
                && !s.stack[0].function.contains("on_sigprof")
        });
        assert!(leaf_first, "stacks must start at the interrupted frame");
        drop(sampler);
    }

    /// Counts its argument down to zero without a frame record, at any
    /// optimization level: while it runs, its caller is only in the link
    /// register (arm64) or at the stack pointer (x86-64), not in the
    /// frame-pointer chain. Its CFI says so, as a compiler's would.
    macro_rules! frameless_leaf {
        ($symbol:literal) => {
            #[cfg(target_arch = "aarch64")]
            std::arch::global_asm!(concat!(
                ".globl ",
                $symbol,
                "\n.p2align 2\n",
                $symbol,
                ":\n",
                ".cfi_startproc\n1:\nsubs x0, x0, #1\nb.ne 1b\nret\n.cfi_endproc\n"
            ));
            #[cfg(target_arch = "x86_64")]
            std::arch::global_asm!(concat!(
                ".globl ",
                $symbol,
                "\n.p2align 4\n",
                $symbol,
                ":\n",
                ".cfi_startproc\n2:\ndec rdi\njnz 2b\nret\n.cfi_endproc\n"
            ));
        };
    }
    #[cfg(target_os = "macos")]
    frameless_leaf!("_otelprofile_frameless_leaf_for_the_cpu_test");
    #[cfg(target_os = "linux")]
    frameless_leaf!("otelprofile_frameless_leaf_for_the_cpu_test");

    unsafe extern "C" {
        fn otelprofile_frameless_leaf_for_the_cpu_test(rounds: u64);
    }

    #[inline(never)]
    fn caller_of_the_frameless_leaf(budget: Duration) {
        let started = thread_cpu();
        while thread_cpu() - started < budget {
            // SAFETY: the loop above, with any nonzero count.
            unsafe { otelprofile_frameless_leaf_for_the_cpu_test(std::hint::black_box(5_000_000)) };
        }
    }

    /// A sample in a function without a frame record still has that
    /// function's caller, as the unwind info says, rather than skipping to
    /// the caller's caller. (The leaf's own name is not checked: assembly has
    /// no debug info, so it symbolizes as a neighbor.)
    #[test]
    fn a_frameless_leaf_keeps_its_caller() {
        let samples = test_support::cpu_samples_of(|| {
            caller_of_the_frameless_leaf(Duration::from_millis(800));
        });
        let in_test: Vec<_> = samples
            .iter()
            .filter(|s| {
                s.stack
                    .iter()
                    .any(|f| f.function.contains("a_frameless_leaf_keeps_its_caller"))
            })
            .collect();
        let total: i64 = in_test.iter().map(|s| s.value).sum();
        assert!(total > 0, "no samples in the test");
        let with_caller: i64 = in_test
            .iter()
            .filter(|s| {
                s.stack
                    .iter()
                    .any(|f| f.function.contains("caller_of_the_frameless_leaf"))
            })
            .map(|s| s.value)
            .sum();
        assert!(
            with_caller * 100 >= total * 98,
            "the caller is on the stack in only {with_caller} of {total} ns: {:?}",
            in_test
                .iter()
                .map(|s| s
                    .stack
                    .iter()
                    .take(3)
                    .map(|f| &*f.function)
                    .collect::<Vec<_>>())
                .collect::<Vec<_>>()
        );
    }
}

/// Test helpers that run the real sampler.
#[cfg(test)]
#[allow(dead_code)] // some helpers are used only by feature-gated tests
pub(crate) mod test_support {
    pub(crate) fn queued_samples() -> Vec<super::ring::RawSample> {
        super::signal::RING.snapshot()
    }

    /// Runs `work` under the real CPU sampler and returns the window's CPU
    /// samples taken on the calling thread.
    pub(crate) fn cpu_samples_of(work: impl FnOnce()) -> Vec<crate::model::Sample> {
        let _sigprof = crate::testing::SIGPROF
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut sampler = crate::cpu::CpuSampler::start().unwrap();
        let name = std::thread::current()
            .name()
            .unwrap_or_default()
            .to_string();
        work();
        let profiles = sampler.collect(
            &mut crate::symbolize::Symbolizer::default(),
            &crate::context::labels,
            0,
            0,
        );
        drop(sampler);
        profiles
            .into_iter()
            .filter(|p| p.kind == crate::model::Kind::Cpu)
            .flat_map(|p| p.samples)
            .filter(|s| {
                s.labels
                    .iter()
                    .any(|(k, v)| &**k == "thread.name" && name.starts_with(&**v))
            })
            .collect()
    }

    pub(crate) fn in_function(samples: &[crate::model::Sample], function: &str) -> i64 {
        samples
            .iter()
            .filter(|s| s.stack.iter().any(|f| f.function.contains(function)))
            .map(|s| s.value)
            .sum()
    }
}
