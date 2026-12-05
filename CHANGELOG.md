# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### arcadedb-protocol 0.5.0

#### Added

- The vendored proto is now the canonical engine contract
  (`ArcadeData/arcadedb-drivers` v0.4.0, server 26.11.1) instead of a
  hand-curated subset. Existing message shapes stay byte-compatible; the
  contract adds the 26.10/26.11 RPCs (vector / hybrid / full-text search,
  time series, graph batch load, extended admin) and new optional fields
  (`effective_isolation`, `leader_address`, `if_not_exists`/`if_exists`,
  database `created`/`dropped`). Compatibility is declared in
  `[package.metadata.arcadedb]` and `MIN_SERVER_VERSION`.
- `ClientOptions::min_server_version` — a `GetServerInfo` round trip after
  connect, failing with `ArcadeDbError::ServerTooOld` below the floor
  (year+month compared; patch releases pass). Off by default.
- Typed status variants for the 26.10.2/26.11.1 semantics, alongside `Rpc`:
  `Unavailable` (database closed/restoring/dropping), `Busy` (admission-gate
  `ABORTED`, retryable), `Cancelled` (terminated server-side), and
  `WriteOutcomeUnknown` (a write that may have applied after a bare
  `UNAVAILABLE` or deadline expiry — reconcile, don't retry). Write paths
  apply the new rule; reads keep the existing funnel.
- `Transaction::effective_isolation` — the level the server actually runs
  (`None` on older servers; `READ_UNCOMMITTED` runs as `READ_COMMITTED`).
- `client.search()` — `vector` (dense and sparse, with `ef_search` /
  SQL-`filter` options), `hybrid` (RRF/DBSF/LINEAR fusion, per-leg weights,
  graph expansion leg), and `full_text` (named index or type properties).
  Transaction-aware; hits decode via `SearchHit::decode::<T>()`.
- `client.ts()` — `write` (empty-tag check, `undeclared_keys` /
  `unreadable_values` drop report), `write_stream`, `query` (bounds,
  projection, tag filters, per-minute `aggregate` buckets, `truncated` flag),
  and `latest`. Module docs state the non-transactional append semantics.
- The 26.10.2 temporal types encode and decode typed: `ZONED_DATETIME` ↔
  `chrono::DateTime<chrono::FixedOffset>`, `LOCAL_TIME` ↔ `chrono::NaiveTime`,
  `OFFSET_TIME` ↔ `OffsetTime`, `DURATION` ↔ `IsoDuration` (openCypher
  months/days/seconds). `zoned_datetime_v` / `local_time_v` / `offset_time_v`
  / `duration_v` are exported for hand-built values.
- `execute_ddl_changed` — runs one `IF NOT EXISTS` / `IF EXISTS` DDL
  statement and reads the `created` / `dropped` result row.
  `Batch::apply_ddl` counts only statements that changed anything.

#### Changed

- `begin_transaction` rejects `TransactionIsolation::Serializable` up front
  (26.11+ servers refuse it with `INVALID_ARGUMENT`); `InvalidInput` names
  the supported levels.
- `commit_transaction` fails with `CommandFailed` when the server answers
  `success = true, committed = false` (rolled back server-side); its writes
  are not durable. Previously only logged.
- Doc-comments on `query`/`execute` state the unary row ceiling
  (`server.grpcQueryMaxResultRows`, default 100000; larger results fail with
  `RESOURCE_EXHAUSTED` on 26.10.2+) and point at `stream_query`.

### arcadedb-migrate 0.3.0

#### Changed

- `arcadedb-protocol` requirement bumped to 0.5.

### arcadedb-record-macros 0.3.1

#### Added

- `RecordEncode` derives map the temporal column types
  (`chrono::NaiveTime`, `OffsetTime` / `IsoDuration`, `DateTime<FixedOffset>`)
  onto their tagged ISO-text wire values.

## [0.4.0] — 2026-10-21

### arcadedb-protocol

#### Added

- `ahash` feature — aHash maps are first-class wire maps: an
  `ahash::AHashMap<String, V>` binds as the wire `Map` (encode, e.g. as a
  `params!` value) and decodes back into an `AHashMap` (decode), with no
  std↔aHash conversion in between. `ahash::AHashSet<T>` decodes from the
  wire list. The crate is re-exported (`arcadedb_protocol::ahash`).
- `fxhash` feature — the same for rustc's FxHash maps
  (`rustc_hash::FxHashMap<String, V>`) and sets
  (`rustc_hash::FxHashSet<T>`); the crate is re-exported as
  `arcadedb_protocol::rustc_hash`.
- `Params::from_map` — build the bound-parameter map from any
  `(name, value)` map (std, aHash, FxHash, BTreeMap, a `Vec`, …).
- `Params` implements `FromIterator<(String, GrpcValue)>`, so it is a valid
  target for the generic map conversions.

#### Changed

- `ToGrpcRecord::to_param_map` and `record::changed_param_map` are now
  generic over the target map type — the caller's choice
  (`std::collections::HashMap`, `ahash::AHashMap`, `rustc_hash::FxHashMap`,
  `Params`, …). The target type must be pinned by the call site:
  ```rust
  let params = dto.to_param_map::<Params>();
  let changed = changed_param_map::<ahash::AHashMap<String, GrpcValue>, _>(&old, &new);
  ```
  A bare `dto.to_param_map()` no longer compiles — the compiler cannot pick
  a map type on its own.

### arcadedb-record-macros

#### Added

- `ahash` / `fxhash` features — the `RecordEncode`/`RecordDecode` derives
  treat `ahash::AHashMap` / `rustc_hash::FxHashMap` fields as wire maps
  (encoded as the wire `Map`, decoded through the protocol's
  `FromGrpcValue` impl), and the matching set types as wire lists. Both
  features are forwarded by `arcadedb-protocol`'s matching feature; using
  such a field without the feature is a compile error naming the fix.

## [0.3.4] — 2026-10-17

### arcadedb-protocol

#### Added

- `QueryResult::rows_all` — typed decode of the whole result set into a
  `Vec<T>`, failing on the first undecodable row (`rows().collect()` as a
  single call).

## [0.3.3] — 2026-09-28

### arcadedb-record-macros

#### Fixed

- `sql!` UPDATE clause-order lint aligned with the documented grammar
  (`UPDATE … SET|REMOVE|CONTENT|MERGE … [UPSERT] [RETURN BEFORE|AFTER|COUNT [expr]] [WHERE …]`):
  - `RETURN` is no longer rejected on a plain `UPDATE … WHERE` (previously
    required `UPSERT`)
  - `RETURN COUNT` is now accepted
  - `RETURN` no longer requires a `WHERE`
  - `REMOVE`, `CONTENT`, and `MERGE` now count as write clauses instead of
    erroring with "UPDATE without SET"
  - the real order traps still fire: `RETURN` must follow the write clause,
    follow `UPSERT` when present, and precede `WHERE`

## [0.3.2] — 2026-09-22

### arcadedb-protocol

#### Fixed

- `TestPool` now scopes slot databases per process (`{prefix}_{owner}_{slot}`) to avoid collisions with `cargo nextest`. Stale slots from dead processes are reclaimed on first checkout (Linux only).

## [0.3.1] — 2026-09-11

### arcadedb-protocol

#### Added

- `SetClause::apply_if` / `FilterClause::apply_if` — conditional composition
  for clause steps that need more than one builder call (a `bind` + `filter`
  pair, or an operator chosen at runtime). `None` passes the clause through
  untouched, so a ladder of `apply_if`s reads as a declarative
  optional-predicate list:
  ```rust
  let filter = FilterClause::new()
      .apply_if(band.min_reviews, |f, min| {
          f.bind("band_min_reviews", min)
              .filter("reviews >= :band_min_reviews")
      })
      .apply_if(band.max_reviews, |f, max| f.lte("reviews", max));
  ```
  Complements the single-call conditionals that already existed
  (`set_opt`, `set_when`, `filter_when`).

## [0.3.0] — 2026-09-08

### arcadedb-protocol

#### Added

- `sql!` macro — write the statement as a literal, get a compile-time syntax
  check for free (clause order, unbalanced delimiters, reserved-word
  placeholders, `DELETE` without `WHERE`, …). Expands to the `&str` unchanged.
- `SetClause::set_expr` — set a column to a server-side expression
  (`count = count + 1`, `checked_at = sysdate()`).
- `create_and_return`-equivalent form for `upsert_returning`.

[0.3.4]: https://crates.io/crates/arcadedb-protocol/0.3.4
[0.3.3]: https://crates.io/crates/arcadedb-protocol/0.3.3
[0.3.2]: https://crates.io/crates/arcadedb-protocol/0.3.2
[0.3.1]: https://crates.io/crates/arcadedb-protocol/0.3.1
[0.3.0]: https://crates.io/crates/arcadedb-protocol/0.3.0
