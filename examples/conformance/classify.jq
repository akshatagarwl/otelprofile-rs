# Classify one stack (root first) of the conformance workload: which thread
# body and leaf it belongs to, and whether every frame the leaf is expected
# under appears, in order. Names are matched as substrings, so demangled
# (`conf::Engine<int>::execute`) and v0-mangled Rust names both match.

def leaves: [
  {leaf: "conf_rust_hot", body: "conf_rust_thread", name: "conf-rust",
   path: ["thread_start", "conf_rust_thread", "conf_rust_hot"]},
  {leaf: "conf_rust_warm", body: "conf_rust_thread", name: "conf-rust",
   path: ["thread_start", "conf_rust_thread", "conf_rust_warm"]},
  {leaf: "conf_deep_leaf", body: "conf_rust_thread", name: "conf-rust",
   path: ["thread_start", "conf_rust_thread", "conf_deep_recurse", "conf_deep_leaf"]},
  {leaf: "conf_libc_cmp", body: "conf_libc_thread", name: "conf-libc",
   # conf_libc_sort tail-calls qsort, so its frame is gone by then.
   path: ["thread_start", "conf_libc_thread", "qsort", "conf_libc_cmp"]},
  {leaf: "conf::detail::cpp_spin", body: "conf_cpp_thread", name: "conf-cpp",
   path: ["thread_start", "conf_cpp_thread", "conf_cpp_run", "conf::Engine<int>::execute",
          "conf::detail::cpp_spin"]}
];

# Whether `pats` appear in `stack` in order.
def in_order($stack; $pats):
  reduce $pats[] as $p ({i: 0, ok: true};
    if .ok then
      (first(range(.i; $stack | length) as $j | select($stack[$j] | contains($p)) | $j) // null) as $k
      | if $k == null then {ok: false} else {i: ($k + 1), ok: true} end
    else . end)
  | .ok;

.stack as $stack
| (first(leaves[] | . as $l | select(any($stack[]; contains($l.body)))) // null) as $body
| (first(leaves[] | . as $l | select(any($stack[]; contains($l.leaf)))) // null) as $leaf
| {
    profiler, thread, value,
    body: ($body.body // null),
    expected_name: ($body.name // null),
    leaf: ($leaf.leaf // null),
    # The workload reading its own CPU clock between leaves, not in one.
    clock: ($leaf == null and any($stack[]; contains("thread_cpu_ns"))),
    path_ok: (if $leaf then in_order($stack; $leaf.path) else false end),
    recurse: ([$stack[] | select(contains("conf_deep_recurse"))] | length),
    depth: ($stack | length)
  }
