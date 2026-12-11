-- Score each profiler's stacks (classified.jsonl) against the workload's own
-- thread CPU clocks (truth.jsonl). Run from the output directory.
--
-- Each profiler profiled its own run of the workload and is compared with
-- that run's truth. sample(1) takes 1 ms wall-clock samples of each thread,
-- not CPU time, so its `captured` moves with scheduling; compare its shares.

CREATE TEMP TABLE s AS
SELECT *, CASE profiler WHEN 'otelprofile' THEN 'otelprofile' WHEN 'pprof-rs' THEN 'pprof'
                        ELSE 'sample' END AS run
FROM read_json('classified.jsonl', columns = {
    profiler: 'VARCHAR', thread: 'VARCHAR', value: 'DOUBLE', body: 'VARCHAR',
    expected_name: 'VARCHAR', leaf: 'VARCHAR', clock: 'BOOLEAN', path_ok: 'BOOLEAN', recurse: 'INTEGER',
    depth: 'INTEGER'})
WHERE body IS NOT NULL;

CREATE TEMP VIEW totals AS
SELECT profiler, any_value(run) AS run, sum(value) AS v FROM s GROUP BY profiler;

CREATE TEMP VIEW truth AS
SELECT run, leaf, cpu_ns::DOUBLE / sum(cpu_ns) OVER (PARTITION BY run) AS share,
       sum(cpu_ns) OVER (PARTITION BY run)::DOUBLE AS run_cpu_ns
FROM read_json('truth.jsonl');

CREATE TEMP VIEW leaves AS
SELECT tot.profiler, tr.leaf, tr.share AS truth_share,
       coalesce(l.v, 0) / tot.v AS profile_share
FROM totals tot
JOIN truth tr ON tr.run = tot.run
LEFT JOIN (SELECT profiler, leaf, sum(value) AS v FROM s GROUP BY ALL) l
       ON l.profiler = tot.profiler AND l.leaf = tr.leaf;

.print 'Per leaf: share of workload CPU (%), truth vs profile'
PIVOT (SELECT profiler, leaf, round(100 * truth_share, 1) AS truth,
              round(100 * profile_share, 1) AS profile FROM leaves)
ON profiler USING any_value(profile) AS profile, any_value(truth) AS truth
ORDER BY leaf;

.print 'Per leaf: samples with every expected caller, in order (%)'
PIVOT (SELECT profiler, leaf, round(100 * coalesce(sum(value) FILTER (WHERE path_ok), 0)
                                     / sum(value), 1) AS full_path
       FROM s WHERE leaf IS NOT NULL GROUP BY ALL)
ON profiler USING any_value(full_path)
ORDER BY leaf;

.print 'Summary (percentages of the samples on workload threads)'
SELECT s.profiler,
       round(any_value(tot.v) / (any_value(tr.run_cpu_ns)
             / CASE any_value(s.run) WHEN 'sample' THEN 1e6 ELSE 1 END), 3) AS captured,
       round(100 * (SELECT sum(abs(truth_share - profile_share)) / 2 FROM leaves l
                    WHERE l.profiler = s.profiler), 1) AS leaf_error,
       round(100 * coalesce(sum(value) FILTER (WHERE clock), 0) / sum(value), 1) AS clock,
       round(100 * coalesce(sum(value) FILTER (WHERE leaf IS NULL AND NOT clock), 0) / sum(value), 1)
         AS no_leaf,
       round(100 * coalesce(sum(value) FILTER (WHERE path_ok), 0) / sum(value), 1) AS full_path,
       round(100 * coalesce(sum(value) FILTER (WHERE thread = expected_name), 0) / sum(value), 1)
         AS thread_named,
       round(100 * sum(value) FILTER (WHERE leaf = 'conf_deep_leaf' AND recurse >= 101)
             / sum(value) FILTER (WHERE leaf = 'conf_deep_leaf'), 1) AS deep_all_101,
       max(depth) AS max_depth
FROM s
JOIN totals tot USING (profiler)
JOIN (SELECT DISTINCT run, run_cpu_ns FROM truth) tr ON tr.run = s.run
GROUP BY s.profiler ORDER BY s.profiler;
