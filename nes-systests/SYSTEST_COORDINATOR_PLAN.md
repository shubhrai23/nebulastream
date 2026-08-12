# Porting systest onto the coordinator API

Working plan. Ordered tasks, each with a "done when" so progress is visible
before the whole thing works.

## Target architecture

One long-lived coordinator for the whole systest invocation. systest stops
being a control plane and becomes a SQL text generator plus a result checker.

The machinery systest used for that, its own catalogs per test file, its DDL
binding, its plan rewriting and its optimizer calls, is gone from the tree,
which is why systest no longer builds. Under the coordinator, SQL text goes in,
the coordinator opens a transaction and calls back into C++ to bind, optimize
and stage inline rows, and the controller deploys. The caller never holds a
catalog, a plan, or a self-chosen query id.

Everything below follows from that inversion.

## Decisions taken

- **One coordinator per invocation**, not per test file. Startup cost stays
  flat as the corpus grows.
- **Name qualification by prefix, not namespaces.** Every catalog-visible name
  gets the test file's key prefixed. Real namespaces are a separate project
  (see "Deferred") and must not block this work.
- **Inline sinks per query.** An anonymous sink has no name, so it cannot
  collide and needs no cleanup. Drop `CREATE SINK` from the emitted SQL and
  inline the sink at each query's `INTO` clause with a unique result file. The
  declared schema goes in as a sink config parameter,
  `SCHEMA(...) AS "SINK"."SCHEMA"`, so the engine still validates the output.
  Accepted cost: the named-sink bind path loses its end-to-end coverage. Add a
  dedicated test for it later.
- **Worker per configuration override.** Each distinct override becomes its own
  `CREATE WORKER` registered at startup, and queries in that group are placed
  on the matching host. Turns a worker lifetime problem into a placement
  problem.

## Decisions still open

Decide each before the task that depends on it, not earlier.

1. Whether emitted DDL is dropped per test file or accumulates for the whole
   run (blocks T7). Accumulating is probably fine: 166 files times a handful of
   entities is a few thousand sqlite rows.
2. Whether remote worker mode stays in scope, or is dropped until the local
   path passes (blocks T16).

## Tasks

### Phase 0: get the tree building

Goal: compile again after the removal of the execution machinery. Nothing is
ported here and no test runs.

**T1. Remove the execution half of systest.**

Delete everything that depends on `QuerySubmitter`, `QueryManager`,
`DistributedQuery`, `DistributedLogicalPlan`, `WorkerCatalog`, `SourceCatalog`,
`SinkCatalog`, `ModelCatalog`, `StatementHandler` and `QueryId`, all already
gone from the tree. Keep the SLT parser, the result comparison core, the
progress tracker, the configuration and the test discovery. Repoint the
`nes-systest-lib` link from the nonexistent `nes-frontend-embedded-lib` to the
coordinator bridge.

Done when: cmake configures, `nes-systest-lib` builds, and the parser test
suite passes. The `systest` binary may exit with "not yet ported".

Depends on: nothing.

Phase result: a tree that compiles, with the parser and result comparison still
covered by their own tests. Every later phase can now be developed against a
building tree rather than a broken one.

### Phase 1: FFI surface (independent of Phase 2, can run in parallel)

Goal: give systest everything it needs back from the coordinator. Statements
already go in. Results come back rendered as strings for the REPL, and the only
wait covers every installed query at once. Per query, the runner needs the id
at submit time, notification when it reaches a terminal state, and the final
state with its error and timestamps.

**T2. Typed statement results.**

Expose what the catalog already holds. A created query carries id, name, state,
start and stop timestamps, an error field and its fragments, and the string
rendering at the boundary is what hides it.

- submit a statement and get the query id back, without waiting for a runtime
  state
- read typed status for one query, including per-fragment error code and
  message
- a structured error from planning failures. Today the `ErrorCode` is lost at
  the throw site, because a planning failure is rethrown as a
  `std::runtime_error` built from the message text.

The same boundary change covers the DDL the lowering step emits. For the
worker, logical source and physical source statements, systest needs to know
each one succeeded and, when one does not, which statement failed and with what
error code. It does not need the created entity back, having generated every
name itself. No expected-error assertion in the corpus attaches to DDL, so a
DDL failure is always a test failure to report rather than something to match.

Add this alongside the existing submit rather than changing it. That one
renders to a string because it exists for the REPL.

Use the query name field for correlation, since the lowering step already
stamps `SET (QUERY.NAME = '<testfilekey>:<n>')`.

Done when: a gtest under `nes-coordinator/bridge/tests/` starts a coordinator,
issues worker, logical source, physical source and sink as SQL, gets a query id
back from the query, reads its status by id and by name, and a negative test
asserts that a specific `ErrorCode` survives a bind failure.

The suite runs the coordinator without an engine, so it stays in the fast unit
tier. Everything a query does once it is deployed, the Running and terminal
states and the `ErrorCode` of a runtime failure, is settled at T7 instead: those
need a worker, fragment status is polled on a five second cadence, and no binary
drives this surface from a command line until the systest slice does.

Depends on: nothing.

**T3. Blocking wait for a single query id.**

One function that blocks until the given query is terminal and returns its
final state. The shutdown wait cannot serve: it matches every query, its cancel
flag is shared, and filtering it to a set would still resolve only once every
query in that set is terminal.

No per-query deadline. Nothing in the current system has one, and there is no
test-level timeout behind it. Adding deadlines is a decision for the runner as
a whole.

Done when: a gtest asserts that a wait on an id nothing matches returns at once
rather than parking forever. The live cases, a wait that returns Completed and
one that returns Failed with its `ErrorCode`, are settled at T7 for the reason
given under T2.

Depends on: T2.

Phase result: the bridge takes any statement and returns a typed result,
including the query id and a structured error carrying its `ErrorCode`, and
blocks on one query until it is terminal. Proven by gtests under the bridge
alone. No systest code calls it yet, which is what lets this phase and Phase 2
run in parallel.

### Phase 2: the rewriter (pure library, no engine, no coordinator)

Goal: turn a `.test` file into SQL text that is safe to submit into one shared
catalog. This is systest's new job, and the rest of the plan is plumbing around
it. Nothing here touches the coordinator, so it builds alongside Phase 1 and
its tests run in milliseconds.

**T4. Name qualification utilities.**

Test file key derived from the path relative to the discovery root, sanitized
into a legal and fold-stable identifier. Forward rename map for emission,
reverse map for un-mangling names in failure output.

Two corpus facts this must handle:

- Nine test file stems are duplicated across directories
  (`benchmark/Nexmark.test` against `benchmark_small/Nexmark.test`, likewise
  `DEBS`, `YahooStreamingBenchmark`, `LinearRoadBenchmark`,
  `LinearRoadBenchmarkTCP`, `ClusterMonitoring`, `Manufacturing`, and the
  `_with_varsized` variants). The stem is not a unique key. This is also a
  pre-existing latent bug: result file paths are keyed on the stem alone, so
  those pairs already overwrite each other in one invocation. It is masked
  today because `benchmark` is in the excluded `large` group.
- Two stems are not legal unquoted identifiers:
  `2025-09-10_BrokenNotFieldAccInJoin` and
  `2026-06-15_RedundantProjectionDropsSwap` (leading digit plus hyphens).

Unquoted identifiers fold to uppercase, so generate mangled names fold-stably
and key the rename map on the canonical form. Read names back through the
canonical-form constructor, never the parsing one, or the name folds twice.

Done when: unit tests cover all nine duplicate stems and both illegal stems.

Depends on: nothing.

**T5. Token-level SQL rewriter.**

Substitute identifiers using the ANTLR lexer, not regex. The query parser
header already includes the lexer, and the managed parser already holds a lexer
and a token stream. Lex the statement, iterate over the tokens, substitute
plain and backquoted identifier tokens found in the rename map.

A textual replace would corrupt `streamSink`, `sinkStream`, and string literals
such as `INTO File(file_path='/data/stream/x.csv')`.

Done when: golden tests, including the two corruption cases above.

Depends on: T4.

**T6. Lower SLT blocks to SQL statements.**

Input: an SLT block plus the test file identity and the working dir. Output: a
list of SQL statements and a set of generated CSV files. This covers:

- `ATTACH INLINE` and `ATTACH FILE` materialize a CSV and emit
  `CREATE PHYSICAL SOURCE FOR x TYPE File SET (file_path='...', host='...')`,
  merging the default CSV parser type
- per-query inline sink with a unique result file path, carrying the schema
  declared in the `.test` file as a config parameter
- `SET (QUERY.NAME = '<testfilekey>:<n>')` stamping for correlation
- host injection from the topology

Done when: golden tests over a handful of representative `.test` files produce
exactly the expected statement list and file set. No coordinator, no engine,
fast tests.

Depends on: T5.

Phase result: a library that takes an SLT block and returns the statement list
and CSV files it lowers to, with every catalog-visible name qualified and
reversible for failure output. Proven by unit and golden tests with no
coordinator behind them.

### Phase 3: prove the design

Goal: find out whether the inversion works, on the narrowest case that can
show it. One test file end to end, nothing optional switched on.

**T7. Vertical slice runner.**

One long-lived coordinator, one worker, one test file, sequential, no
configuration overrides, no differential queries, no expected errors. Register
the worker from the topology at startup, then per test file emit the DDL, then
per query submit, wait, and check.

Done when: one nominated test file passes end to end through a
`systest_ported` target.

Also carries what T2 and T3 could not prove without an engine: a query observed
Running and then terminal, a wait that returns Completed, and a runtime failure
whose fragment carries the `ErrorCode` the worker raised. That last one is worth
asserting deliberately rather than assuming, because T9 depends on the code
surviving the worker's status snapshot and nothing has confirmed it yet.

Depends on: T2, T6.

This is where the design is proven or not. Reach it early.

Phase result: one test passing through the real path, coordinator included.
Everything after this is widening, not designing. If the phase does not reach a
passing test, the target architecture is wrong and the remaining phases are
void.

### Phase 4: widen the corpus

Goal: take the corpus from one passing file to all of them, one feature at a
time.

Build a scoreboard first: run all 166 files and report the pass count. Every
task below should move that number, and the number is the review artifact.

- **T8. Concurrency**, n queries in flight. One thread per submitted query,
  each parked on the single-id wait, writing its final status into a concurrent
  queue the runner reads. Use the folly queue already in the dependencies. This
  is the shape the runner's loop expects, so only the method underneath it is
  new.

  The alternative is an any-terminal wait inside the coordinator, which needs a
  per-consumer cursor or an acknowledgement so a completion is not reported
  twice. One thread per query avoids that, and the concurrency option defaults
  to 6. Revisit if it is ever raised to a few hundred, since both the thread
  count and the coordinator's parked-wait list grow with it. The runner loop is
  unaffected either way if that wait arrives later.

  Depends on T3.
- **T9. Expected errors**, 28 assertions across 14 files. Depends on T2.
- **T10. Result schema wiring** for inline sinks: emit the declared schema as a
  sink config parameter, and use the same declaration as the expected schema
  for the result check. No FFI dependency.
- **T11. Sequential execution** (`runAfter`).
- **T12. Differential queries**.
- **T13. Configuration overrides** as worker-per-config. Three prerequisites,
  none of them needed before this task starts.
  - *Worker config is discarded at bind time.* The `CREATE WORKER` bind path
    reads only `DATA`, `CAPACITY` and `DOWNSTREAM`, and leaves the config map
    empty. Everything else in `SET (...)` is accepted and dropped with no
    error. Worker-per-config does not work until that map is populated and
    reaches the worker. Because there is no error, workers would start on
    default settings and tests would pass or fail for reasons unrelated to
    what they assert.
  - *A worker has two addresses.* `host_addr` is the primary key, `data_addr`
    is a separate unique key that must differ from it. `CREATE WORKER` takes
    the host positionally and the data address from `SET (DATA = '...')`, which
    defaults to the empty string. The emitted DDL must supply a distinct data
    address per worker, or the second `CREATE WORKER` violates the unique
    constraint.
  - *Check whether operator buffer size can be set per query first.* Five of
    the nine distinct override combinations in the corpus are
    `worker.default_query_execution.operator_buffer_size`, and eleven of the
    eighteen files using overrides share one value of it. The `default_` prefix
    suggests a per-query override exists. If it does, those variants need no
    worker of their own and the fleet drops from about nine workers to about
    four.

  Fleet cost at default settings: each worker allocates its pooled buffer share
  up front and writes a marker word across it, so the memory is resident from
  startup rather than reserved address space. That is 128 MiB of a 256 MiB
  budget, plus four engine threads. Nine workers is about 2 GiB resident and
  low thirties of threads before any query runs, and one corpus override asks
  for 2 GiB on its own. If that is too much, start each worker when a test in
  its group first runs, or lower the default budget for systest workers, which
  process tiny inputs.
- **T14. Multi-node topologies**, including the `allow_source_placement` and
  `allow_sink_placement` allowlists, which have no coordinator counterpart and
  today determine the default host choice. Injecting `host=` explicitly in the
  rewritten DDL is the cheapest fix.
- **T15. Benchmark mode**. Elapsed time comes from the query start and stop
  timestamps. Bytes and tuples processed can be computed by systest, since it
  generates the source files.
- **T16. Remote worker mode**. Omitting the worker factory already makes the
  controller use remote gRPC workers, so this is mostly configuration.

Order within the phase is by how many test files each unblocks, so T8 and T9
first.

Phase result: the scoreboard reads 166 of 166, or reads lower with a written
reason per remaining file. Any feature dropped on purpose, such as remote
worker mode, is recorded as a decision rather than left as a gap.

### Phase 5: finish

Goal: remove the scaffolding the port needed, so one code path is left.

**T17. Cleanup.** Remove the T1 scaffolding and fold the separate ported target
back into systest itself.

Phase result: systest is the ported runner, with no port-only target and no
parallel code path behind it.

## Standing gotchas

- Un-mangle names in systest's own failure output from the start. A failing
  test that prints `BENCHMARK_NEXMARK_BID` where the author wrote `bid` is hard
  to debug, and the reverse map from T4 makes it cheap to avoid.
- The corpus has no qualified field references (`source.field`), and joins use
  subquery renaming rather than qualification. That is what makes prefixing
  safe. If a future test introduces `a.x = b.y`, the rewriter must be extended
  to leave field qualifiers alone.
- The CSV header written by the sink embeds the source name
  (`window$val_i8_i8:INT32:IS_NULLABLE`). Expected and actual schemas both come
  from the renamed world, so a consistent prefix does not affect the
  comparison. Do not rename inconsistently.

## Deferred

### Topology as SQL

The topology lives in `nes-systests/configs/topologies/*.yaml`, and its
`workers:` block carries the same fields `CREATE WORKER` takes: host, data
address, capacity, downstream and a config block. The direction is to replace
those files with SQL files that systest submits at startup, so a worker is
described one way instead of two.

Out of scope for the port, and self-contained enough to do on its own. It needs
the worker config passthrough from T13 first, because the config block
sets values the bind path currently discards, and it needs an answer for
`allow_source_placement` and `allow_sink_placement`, which are placement policy
rather than worker properties and have no `CREATE WORKER` counterpart.

### Real namespaces

All qualification is behind one function, roughly
`qualify(testFileKey, name) -> string`. It returns `BENCHMARK_NEXMARK_BID`
today and `BENCHMARK_NEXMARK.BID` once namespaces exist, with identical call
sites. The token rewriter, both maps, and the prefix-uniqueness fixes are
reusable unchanged.

Namespaces split into two projects of very different size:

- Qualified name stored as a single canonical string: no Rust, no migration, no
  trigger changes. C++ only, roughly one focused PR.
- A real namespace column: composite keys on `logical_source`, `sink` and
  `ml_model`, a two-column FK from `physical_source`, and about 46 name-filter
  sites in the model crate. Two to three PRs. The triggers do not reference
  those name columns, which keeps the risk down.

The hard part in either case is name resolution, not storage.
`SELECT stream.id FROM filter.stream` uses dots for two different things, and
the coordinator has no session, so there is nowhere to put `USE <namespace>`.
That needs a written design note before any code.
