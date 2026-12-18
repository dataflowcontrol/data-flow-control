# Changelog

## 0.3.2

- Prove singleton DIMENSION output at registration, or require an unambiguous
  equality binding from the source or proposed sink row to a provably unique
  dimension key. Missing keyed rows cannot silently drop candidates or permit writes.
- Existing multirow dimensions without a provable binding are rejected. Use an
  explicit quantified subquery or a scalar aggregate when a policy intentionally
  examines several rows. See developer-docs/policy-registration-catalog.md.

## 0.3.1

- Bind aliased derived tables, positional set operations such as `UNION`,
  and correlated expression subqueries such as `NOT EXISTS` inside
  `DIMENSION` queries. Registration still verifies dependencies and rejects
  unsupported scopes rather than skipping validation.

## 0.3.0

- **Python API change:** `Connection.execute()` returns an `ExecutionOutcome`
  with `status`, `sql_result`, and `messages`, not a bare backend cursor. RETRY
  returns `status="retry"` and no SQL result; KILL and unexpected failures still
  raise. `fetchall()` and `fetchone()` preserve row results and raise
  `RetryViolation` if the statement is rejected.
- Support `ON FAIL NOTIFY('message')` on DuckDB tool input sinks. Evaluate
  before dispatch and attach the result's notices only after successful tool
  execution. RETRY suppresses NOTIFY if both policies fail.

## 0.2.4

- Validate physical relations referenced by policy CONSTRAINT subqueries at registration.
- Bind supported DuckDB DIMENSION and CONSTRAINT expressions against an isolated,
  empty copy of the typed schema before registering policies. Report unsupported
  cases as catalog-only; they do not receive backend validation.

## 0.2.3

- Recognize CAST-wrapped aggregates when placing grouped source policies.
- Support source-only aggregate predicates with separate sink checks through
  deterministic projection wrappers over a grouped input. Unsupported wrappers
  retain explicit errors; this does not promise arbitrary nested SQL coverage.

## 0.2.2

- Bind sink and `_OUTPUT_` fields inside policy-constraint subqueries, including
  correlated EXISTS/NOT EXISTS and table-function arguments. Preserve local
  SELECT, CTE and set-branch aliases. Reject substitutions that could capture
  projected columns instead of silently changing their meaning. This does not
  extend provenance support for nonmonotonic action queries.

## 0.2.1

- Preserve KILL aborts for constant-false candidate policies instead of allowing
  optimizer filtering to silently return no rows. Genuine empty candidates and
  legacy NULL filtering retain their existing behavior.
- Bind source, sink, and `_OUTPUT_` references inside `IS NULL` and `IS NOT NULL`
  predicates, including INSERT output expressions.

## 0.2.0

### Native RETRY and resolution placement

- PGN supports `ON FAIL RETRY('exact feedback')`. Python raises `RetryViolation`
  containing the actual failing policies' stable IDs and authored messages.
- RETRY executes one SQL statement and aborts on failure; it does not preflight,
  replay SQL, or automatically invoke a model to repair it.
- Non-splittable resolutions share an effect stage, ordered KILL, REMOVE, RETRY,
  then UDF. UDF failures are determined once; selected repairs compose in UDF
  definition-registration order. UDF registration accepts splittability metadata.
- RETRY is implemented for DuckDB, SQLite, PostgreSQL, and DataFusion within the
  documented query-shape and write limits. See the README Supported matrix.

### Migration from 0.1.x

- Every policy SOURCE and SINK needs an explicit catalog entry. Physical policy
  columns are validated at registration; rejected batches do not allocate IDs.
  Python `Connection` reads actual database metadata. Standalone planners, native
  callers, and the CLI must provide a catalog; the CLI accepts `--catalog PATH`.
- Native policy registration and catalog-free constructors are now fallible.
  See `developer-docs/policy-registration-catalog.md` for API details.
- A policy applies only if every ordinary SOURCE contributes. Source-attribute
  shorthand requires uniqueness for the entire policy, including OR/NOT cases.
- No-SINK `_OUTPUT_` policies apply only when every referenced public output
  attribute exists. Missing attributes skip the whole policy; present NULLs do not.
- Replace the earlier candidate/preflight retry wrapper with native feedback
  handling. Tool dispatch occurs only after a successful protected query.

### Limits

SQLite RETRY requires SQLite 3.44 or newer and buffers results before returning a
cursor. DataFusion RETRY is SELECT-only. PostgreSQL preserves existing helper
setup commits and rollback-on-error behavior. ClickHouse and Umbra do not support
RETRY. Unsupported provenance/binding shapes fail explicitly; this release does
not promise arbitrary SQL coverage. See `developer-docs/tool-retry.md`.
