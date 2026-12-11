# Conformance: is the CPU profile right?

A workload whose CPU profile is known, profiled by otelprofile, by pprof-rs
(configured as [sigiro](https://sigiro.com) used it: `cpp` and
`framehop-unwinder`) and, on macOS, by Apple's `sample(1)` from outside the
process. Each profile is scored against the workload's own thread CPU clocks.

```sh
examples/conformance/run.sh <sigiro-binary> [seconds] [out-dir]
```

otelprofile sends to a scratch sigiro, read back with SQL. The build uses
release settings with thin LTO, one codegen unit and line tables. Needs `jq`
and `duckdb`.

On Linux, run it in a container from any host with Docker: the workload
builds and runs in the image and sends to the host's sigiro.

```sh
CONF_IMAGE=rust:alpine examples/conformance/run.sh <sigiro-binary>   # musl
CONF_IMAGE=rust:latest examples/conformance/run.sh <sigiro-binary>   # glibc
```

## The workload

Three named threads, each burning CPU in known places (see `src/main.rs`):

| Thread | Leaf | What it checks |
|---|---|---|
| `conf-rust` | `conf_rust_hot`, `conf_rust_warm` | shares (60%, 30%) |
| `conf-rust` | `conf_frameless_leaf` under `conf_rust_warm` | the caller of a function without a frame record |
| `conf-rust` | `conf_deep_leaf` | 101 recursive frames, under the 128-address limit |
| `conf-libc` | `conf_libc_cmp` | a callback from libc `qsort`: system-library frames and their names |
| `conf-cpp` | `conf::detail::cpp_spin` | C++ through a virtual call and a class template: demangling |

## The score

| Column | Meaning |
|---|---|
| `captured` | sampled CPU / measured CPU; for `sample(1)`, 1 ms wall samples / CPU ms |
| `leaf_error` | half the summed difference between leaf shares and measured shares |
| `clock` | samples in the workload reading its own CPU clock between leaves |
| `no_leaf` | samples on a workload thread in no known leaf |
| `full_path` | samples with every expected caller of their leaf, in order |
| `thread_named` | samples labelled with their thread's name |
| `deep_all_101` | deep-leaf samples with all 101 recursive frames |

## Results

Apple M4, macOS 27.0.1, 30 s per profiler:

| | otelprofile before | otelprofile after | pprof-rs 0.15 | `sample(1)` |
|---|---:|---:|---:|---:|
| `full_path` | 30.7% | 95.0% | 65.4% | 99.8% |
| `qsort` leaf `full_path` | 0% | 99.9% | 0% | 100% |
| C++ leaf found | 0% | 100% | 100% | 100% |
| `thread_named` | 100% | 100% | 0% | 100% |
| `leaf_error` | 20.4% | 3.4% | 1.2% | 1.2% |

The fixes in "after":

1. The caller of a frameless function is kept on macOS.
2. macOS system-library frames get their real names.
3. C++ names are demangled.

pprof-rs drops system-library frames, so its `qsort` stacks skip from the
closure straight to the comparator. It labels threads with numbers on macOS.

Linux arm64 in OrbStack on the same Mac, 30 s per profiler:

| | otelprofile before, musl | otelprofile after, musl | otelprofile after, glibc | pprof-rs 0.15, musl | pprof-rs 0.15, glibc |
|---|---:|---:|---:|---:|---:|
| `full_path` | 100%¹ | 99.4% | 99.6% | 67.5% | 67.4% |
| `qsort` leaf share, profile / truth | 0 / 33.9% | 33.1 / 34.0% | 31.4 / 34.4% | 0 / 34.5% | 0 / 33.4% |
| `leaf_error` | 33.9% | 2.8% | 2.9% | 19.3% | 17.4% |
| `thread_named` | 100% | 100% | 100% | 0% | 100% |

¹ Of the samples it kept: every sample on the `qsort` thread was lost,
because the unwinder stopped at musl's signal restorer.

"After" unwinds from the interrupted registers with framehop instead of
through the signal frame. On x86-64 musl, a sample inside one of musl's own
C functions (`raise`, `qsort`) still loses its callers: musl is built with
neither unwind tables nor frame pointers there, so no unwinder can find
them.

## Known bias: samples gather at system calls on macOS

Both in-process profilers put more samples on the workload's
`clock_gettime` calls than those calls cost: otelprofile 4.8% and pprof-rs
2.3% of samples, against 0% for `sample(1)`. Both sample with `ITIMER_PROF`
signals. pprof-rs shows less because its blocklist drops samples that land
in libc. The extra samples land at system calls, which fits a signal held
until the thread next leaves the kernel. The two calls between sorts are
negligible CPU, so `clock` counts these samples apart from the leaves.
