#!/usr/bin/env bash
# Score otelprofile's sampler and unwinder against pprof-rs and Apple's
# sample(1) on a workload whose CPU profile is known (see src/main.rs).
#
# Usage: examples/conformance/run.sh <sigiro-binary> [seconds] [out-dir]
#
# otelprofile sends to a scratch sigiro, read back over SQL. pprof-rs writes
# its report. sample(1) (macOS only) samples the same workload from outside
# the process. Each becomes stacks.jsonl: {"profiler", "thread", "stack" (root
# first), "value"}, which score.sql compares with the workload's own thread
# CPU clocks.
#
# CONF_IMAGE=rust:alpine (or rust:latest for glibc) builds and runs the
# workload in that Docker image instead, sending to this machine's sigiro
# through host.docker.internal; CONF_PLATFORM=linux/amd64 picks the
# architecture.
set -euo pipefail

sigiro=${1:?usage: run.sh <sigiro-binary> [seconds] [out-dir]}
seconds=${2:-20}
out=${3:-/tmp/otelprofile-conformance}
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
image=${CONF_IMAGE:-}
http=39980 otlp=39981 grpc=39982

rm -rf "$out"
mkdir -p "$out"
: > "$out/stacks.jsonl"

export CARGO_PROFILE_RELEASE_LTO=thin CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1 \
  CARGO_PROFILE_RELEASE_DEBUG=line-tables-only
if [ -n "$image" ]; then
  platform=${CONF_PLATFORM:-}
  tag=$(echo "$image $platform" | tr ':/ ' '---')
  container=(docker run --rm ${platform:+--platform "$platform"} -v "$root":/src -v "$out":/out
    -v "conformance-$tag-target":/target -v "conformance-$tag-cargo":/usr/local/cargo/registry
    -e CARGO_TARGET_DIR=/target -e CARGO_PROFILE_RELEASE_LTO -e CARGO_PROFILE_RELEASE_CODEGEN_UNITS
    -e CARGO_PROFILE_RELEASE_DEBUG -e CONF_SERVICE=conformance
    -e OTEL_EXPORTER_OTLP_ENDPOINT="http://host.docker.internal:$otlp" -w /src "$image")
  "${container[@]}" sh -c 'if command -v apk > /dev/null; then apk add -q musl-dev make g++; fi
    cargo build --release -q -p otelprofile-conformance'
  # workload <mode> <seconds> <dir under out-dir>
  workload() { "${container[@]}" /target/release/otelprofile-conformance "$1" "$2" "/out/$3"; }
else
  cargo build --release -q -p otelprofile-conformance --manifest-path "$here/Cargo.toml"
  bin="$(cargo metadata --format-version 1 --no-deps --manifest-path "$here/Cargo.toml" |
    jq -r .target_directory)/release/otelprofile-conformance"
  workload() {
    OTEL_EXPORTER_OTLP_ENDPOINT="http://127.0.0.1:$otlp" CONF_SERVICE=conformance \
      "$bin" "$1" "$2" "$out/$3"
  }
fi

env -i PATH="$PATH" HOME="$out" SIGIRO_BIND=127.0.0.1 SIGIRO_AGENT_LOGS=off \
  "$sigiro" serve --data-dir "$out/sigiro" --http-port $http \
  --otlp-http-port $otlp --otlp-grpc-port $grpc > "$out/sigiro.log" 2>&1 &
receiver=$!
trap 'kill $receiver 2> /dev/null || true' EXIT
for _ in $(seq 1 60); do curl -sf "http://127.0.0.1:$http/health" > /dev/null && break; sleep 1; done

echo "otelprofile: ${seconds}s"
workload otelprofile "$seconds" otelprofile
sleep 3
curl -s -H 'Content-Type: text/plain' "http://127.0.0.1:$http/v1/query" --data \
  "SELECT json_extract_string(labels, '$.\"thread.name\"') AS thread, stack_trace AS stack,
          sum(value) AS value
   FROM sigiro_profiles
   WHERE service_name = 'conformance' AND profile_type = 'cpu'
   GROUP BY ALL" |
  jq -c '.[] | {profiler: "otelprofile", thread: (.thread // ""), stack, value}' >> "$out/stacks.jsonl"

echo "pprof-rs: ${seconds}s"
workload pprof "$seconds" pprof
jq -c '{profiler: "pprof-rs", thread, stack, value: .value_ns}' "$out/pprof/pprof.jsonl" >> "$out/stacks.jsonl"

if [ -z "$image" ] && [ -x /usr/bin/sample ]; then
  echo "sample(1): ${seconds}s"
  mkdir -p "$out/sample"
  "$bin" none "$((seconds + 2))" "$out/sample" > "$out/sample/pid" &
  workload=$!
  sleep 1
  /usr/bin/sample "$(head -1 "$out/sample/pid")" "$seconds" 1 -file "$out/sample/sample.txt" > /dev/null 2>&1
  wait $workload
  # The call graph is an indented tree of counts: a node's own samples are
  # its count minus its children's.
  awk '
    /^Call graph:/ { on = 1; next }
    /^Total number in stack/ { flush(); on = 0 }
    !on { next }
    /^    [0-9]+ Thread_/ {
      flush()
      thread = $0; sub(/^ *[0-9]+ Thread_[0-9]+:? */, "", thread); sub(/ *DispatchQueue.*/, "", thread)
      next
    }
    match($0, /[0-9]/) {
      depth = RSTART; rest = substr($0, RSTART)
      count = rest + 0; name = substr(rest, index(rest, " ") + 1); sub(/  \(in .*/, "", name)
      while (top > 0 && sdepth[top] >= depth) pop()
      if (top > 0) child[top] += count
      top++; sdepth[top] = depth; scount[top] = count; sname[top] = name; child[top] = 0
    }
    function pop(  i, path) {
      if (scount[top] - child[top] > 0) {
        path = sname[1]; for (i = 2; i <= top; i++) path = path "\037" sname[i]
        printf "%s\t%d\t%s\n", thread, scount[top] - child[top], path
      }
      top--
    }
    function flush() { while (top > 0) pop() }
  ' "$out/sample/sample.txt" |
    jq -R -c 'split("\t") | {profiler: "sample(1)", thread: .[0], value: (.[1] | tonumber), stack: (.[2] | split("\u001f"))}' \
      >> "$out/stacks.jsonl"
fi

for p in otelprofile pprof sample; do
  if [ -f "$out/$p/truth.json" ]; then jq -c --arg p "$p" '.leaves[] + {run: $p}' "$out/$p/truth.json"; fi
done > "$out/truth.jsonl"
jq -c -f "$here/classify.jq" "$out/stacks.jsonl" > "$out/classified.jsonl"
(cd "$out" && duckdb -c ".read $here/score.sql")
echo "evidence: $out"
