# FKEY: an oracle for foreign keys

Status: design. Nothing in this document is implemented. A prototype
harness ran the examples on turso commit c868177, the submodule commit.

## Goal

FKEY tests the foreign key (FK) code of turso. It runs through tursopg (the
PostgreSQL frontend) and through the SQLite frontend. It works like LATERAL:
it takes an oracle SELECT, builds its SQL from the tables of the test case,
and compares results that must agree.

## Why the other oracles do not find FK bugs

- The harness keeps FK enforcement off. This is the tursopg default (gap
  D-01 of the turso conformance tests, turso issue #10273). Thus a
  `REFERENCES` clause in a seed has no effect.
- The other oracles compare forms of one query on the same rows. An FK bug
  shows in a write. The statement changes the wrong child rows, or it does
  not fail when it must, or it fails when it must not.

## The idea

FKEY makes two pairs of tables. Each pair has a parent table and a child
table:

- The real pair has the FK.
- The shadow pair has the same columns, keys and defaults, but no FK.

FKEY runs one test statement on the real pair, for example
`DELETE FROM fk0p AS v0 WHERE p`. turso must then do the FK work: an action
on the child rows, or an error.

On the shadow pair, plain SQL does the same work. An UPDATE or a DELETE on
the shadow child does the action. Then the test statement runs on the
shadow parent. Two counts tell if the real statement must fail.

This model uses only UPDATE, DELETE and SELECT, which the other oracles
test. It does not use the FK code of turso. Thus a bug in the FK code makes
the real pair and the shadow pair different.

## Example

The tables of the test case and the oracle SELECT:

```sql
CREATE TABLE v0 (c1 int, c2 date, c3 text);
INSERT INTO v0 VALUES (1, '2020-01-01', 'a'), (2, '2021-01-01', 'b'), (3, NULL, 'c'), (4, '2021-01-01', 'd');
CREATE TABLE v1 (c4 date, c5 int);
INSERT INTO v1 VALUES ('2020-01-01', 10), ('2021-01-01', 20), ('1999-01-01', 30), (NULL, 40);
SELECT c3 FROM v0 WHERE v0.c1 > 1;
```

The parent copies `v0` with `c2` as the parent key. The child takes its
rows from `v1`, the other table with a `date` column. The predicate
`v0.c1 > 1` of the oracle SELECT becomes the WHERE clause of the test
statement.

Form 0 makes the two pairs and selects the real rows:

```sql
CREATE TABLE fk0p (c1 int, c2 date PRIMARY KEY, c3 text);
CREATE TABLE fk0c (r0 date REFERENCES fk0p (c2) ON DELETE SET NULL ON UPDATE CASCADE, n0 int);
CREATE TABLE fk0ps (c1 int, c2 date PRIMARY KEY, c3 text);
CREATE TABLE fk0cs (r0 date, n0 int);
INSERT INTO fk0p SELECT c1, c2, c3 FROM v0 WHERE c2 IS NOT NULL ON CONFLICT DO NOTHING;
INSERT INTO fk0c SELECT c4, c5 FROM v1 WHERE c4 IS NULL OR c4 IN (SELECT c2 FROM fk0p);
INSERT INTO fk0ps SELECT * FROM fk0p;
INSERT INTO fk0cs SELECT * FROM fk0c;
SELECT 'p', c1, c2, c3, c1 IS NULL, c3 IS NULL FROM fk0p;
SELECT 'c', r0, n0, r0 IS NULL, n0 IS NULL FROM fk0c;
```

Form 1 is the model:

```sql
UPDATE fk0cs SET r0 = NULL WHERE r0 IN (SELECT v0.c2 FROM fk0ps AS v0 WHERE v0.c1 > 1);
DELETE FROM fk0ps AS v0 WHERE v0.c1 > 1;
SELECT 'model:orphans', count(*) FROM fk0cs
  WHERE r0 IS NOT NULL AND NOT EXISTS (SELECT 1 FROM fk0ps WHERE fk0ps.c2 = fk0cs.r0);
SELECT 'p', c1, c2, c3, c1 IS NULL, c3 IS NULL FROM fk0ps;
SELECT 'c', r0, n0, r0 IS NULL, n0 IS NULL FROM fk0cs;
```

Form 2 is the test statement:

```sql
DELETE FROM fk0p AS v0 WHERE v0.c1 > 1;
```

Form 3 is the last two SELECT statements of form 0: it selects the real
rows again.

The model predicts no error and this state (the SQLite frontend output):

```text
model:orphans|0
p|1|2020-01-01|a|0|0
c|2020-01-01|10|0|0
c|NULL|20|1|0
c|NULL|40|1|0
```

PostgreSQL 16 and the SQLite frontend give this state in form 3: Pass.
tursopg fails the DELETE and keeps all rows: Fail.

```text
BEGIN VERI 2
ERROR:  invalid input syntax for type date: "7671"
END VERI 2
```

This is finding 25 in `docs/turso-bugs.md`. The FK actions of tursopg fail
on every `date`, `time`, `timestamp` and `timestamptz` key.

## The four forms

The oracle returns four forms. A form can hold several statements. The
parser reads a statement list as one tree, and `ir_to_string` prints it as
one form. The harness skips the empty statement after the last `;`. The
forms run in this order:

| Form | Statements | Output block |
|---|---|---|
| 0 | Create the real pair and the shadow pair. Fill the real pair. Copy the real rows into the shadow pair. Select the real rows. | The real state before the test statement |
| 1 | The model: the RESTRICT count, the action on the shadow child, the test statement on the shadow parent, the orphan count, the shadow rows | The counts and the predicted state |
| 2 | The test statement on the real pair | Empty, or the error |
| 3 | Select the real rows | The real state after the test statement |

Each state SELECT starts its rows with a tag (`'p'` or `'c'`). It adds
`col IS NULL` for each column, because the harness prints NULL as nothing.
The count rows start with `model:`, so the oracle can find them in block 1.

## Verdict rules

The model predicts an error when the RESTRICT count or the orphan count is
more than zero.

| Model | Block 2 | Block 3 | Verdict |
|---|---|---|---|
| No error | No error | Same as the predicted state | Pass |
| No error | No error | Not the predicted state | Fail: wrong child rows |
| No error | An error | Any | Fail: a false error |
| Error | An FK error | Same as block 0 | Pass |
| Error | An FK error | Not block 0 | Fail: the statement was not rolled back |
| Error | No error | Any | Fail: a missing check |
| Error | Another error | Any | Error: not compared |

The verdict is also Error when block 0, 1 or 3 holds an error.

An FK error is an error whose message holds `foreign key constraint`,
with the letter case ignored. tursopg and SQLite both write these words.
The SQLite schema error `foreign key mismatch` is not an FK error.

The engine replaces each block that holds an error with the word `Error`
(`extract_query_result`). FKEY needs the error text, and it needs the count
rows of block 1 apart from the state rows. Thus FKEY reads its four blocks
from the raw output (`AllCompRes::res_str`) in `compare_results`. It does
not use `v_res`.

States are compared as sorted multisets with `shape::compare_row_sets`,
because a write can change the order of the rows. In PostgreSQL 16, the
child row that the action changes moves to the end of the table. Forms 1
and 3 of the example show this.

## The model of each action

The model uses these names:

- `ps` and `cs`: the shadow parent and the shadow child.
- `k` and `r`: the parent key and the child key.
- `p`: the predicate of the oracle SELECT.
- `e`: the new key expression of an UPDATE test statement.

The old keys of a DELETE are `SELECT v0.k FROM ps AS v0 WHERE p`. The old
keys of an UPDATE are only the keys that change:
`SELECT v0.k FROM ps AS v0 WHERE p AND v0.k IS DISTINCT FROM e`.

The model uses the ON DELETE action for a DELETE and the ON UPDATE action
for an UPDATE:

| Action | Model statement before the test statement | The real statement must fail when |
|---|---|---|
| NO ACTION | None | The orphan count is more than zero |
| RESTRICT | None | The RESTRICT count is more than zero |
| CASCADE on DELETE | `DELETE FROM cs WHERE r IN (old keys)` | The orphan count is more than zero (not expected) |
| CASCADE on UPDATE | `UPDATE cs SET r = (SELECT e FROM ps AS v0 WHERE v0.k = cs.r) WHERE r IN (old keys)` | The orphan count is more than zero (not expected) |
| SET NULL | `UPDATE cs SET r = NULL WHERE r IN (old keys)` | The orphan count is more than zero (not expected) |
| SET DEFAULT | `UPDATE cs SET r = <default> WHERE r IN (old keys)` | The orphan count is more than zero: the default is not a parent key |

The orphan count comes after the test statement:
`SELECT count(*) FROM cs WHERE r IS NOT NULL AND NOT EXISTS (SELECT 1 FROM ps WHERE ps.k = cs.r)`.
For a key of two columns, a child row is an orphan only when all its key
columns are NOT NULL (MATCH SIMPLE).

The RESTRICT count comes before the model changes a row:
`SELECT count(*) FROM cs WHERE r IN (old keys)`.

A test statement on the child (`INSERT INTO c ...` or `UPDATE c SET r = ...`)
runs on the shadow child too. The real statement must fail when the orphan
count is more than zero.

The table that follows gives the results of PostgreSQL 16.15, SQLite
3.53.1, tursopg and the turso SQLite frontend. The two reference databases
obey the model in each case:

| Case | PostgreSQL 16 | tursopg | SQLite | turso SQLite |
|---|---|---|---|---|
| `date` key, ON DELETE SET NULL | Child key is NULL | Error: invalid input syntax for type date | Child key is NULL | Child key is NULL |
| A key moves to another row in one UPDATE, ON UPDATE RESTRICT | FK error | FK error | FK error | FK error |
| The same, ON UPDATE NO ACTION | No error | No error | No error | No error |
| `UPDATE p SET k = k`, ON UPDATE RESTRICT | No error | No error | No error | No error |
| ON DELETE SET DEFAULT, the default is not a parent key | FK error | FK error | FK error | FK error |
| Key of two columns, one child column is NULL | No check | No check | No check | No check |
| `ALTER TABLE c ADD FOREIGN KEY` with an orphan | FK error | FK error | No such statement | No such statement |
| FK to `p (b, a)` when the UNIQUE constraint is `(a, b)` | Accepted | Refused as not supported | Accepted | `foreign key mismatch` (turso #12120) |

"A key moves" is `UPDATE p SET k = k - 1` on the keys 1 and 2 when a child
row has the key 1. After the statement, the key 1 exists again on another
row. NO ACTION permits this. RESTRICT does not.

## The scenario generator

FKEY takes a SELECT on one table with a WHERE clause, like DQE and LATERAL:
`SELECT ... FROM t [AS a] WHERE p`. It reads the tables, the columns and
the declared types from the instantiation context. LATERAL already has
this code (`tables_of` in `lateral.rs`). FKEY moves it into a module that
both oracles use.

The generator makes these choices with the random generator of the
mutator:

- The parent: all columns of `t`, with the declared types of `t`. All
  columns are necessary because the predicate can name any of them.
- The parent key: one column, or two columns, of a key type (see the
  next section). It is a PRIMARY KEY or a UNIQUE constraint.
- The parent rows: `INSERT INTO fkNp SELECT ... FROM t WHERE k IS NOT NULL
  LIMIT 50 ON CONFLICT DO NOTHING`. Each key value of `t` gets one parent
  row.
- The child key: the same declared type as the parent key, with the type
  modifiers. A key of two columns can name the parent columns in another
  order. PostgreSQL mode does not make that FK, because tursopg refuses
  it.
- The child payload: one or two columns. Their names (`r0`, `n0`) are not
  names of parent columns, so the predicate cannot read them in a
  subquery.
- The child rows: from `t` itself (each parent key gets children) or from
  another table with a column of the same declared type. The filter
  `r IS NULL OR r IN (SELECT k FROM fkNp)` makes the start state valid.
  A parent key can have several children, and a child key can be NULL.
- The actions: ON DELETE and ON UPDATE, each one of NO ACTION, RESTRICT,
  CASCADE, SET NULL and SET DEFAULT. SET DEFAULT gets a DEFAULT clause
  with a value from the context, or a parent key. Without a DEFAULT
  clause, the default is NULL.
- An index on the child key, or no index.
- The test statement, one of:
  - `DELETE FROM fkNp AS a WHERE p`
  - `UPDATE fkNp AS a SET k = e WHERE p`, where `e` is another column of
    the same type, the key itself, NULL (UNIQUE key only), or a literal
    of the context
  - `INSERT INTO fkNc SELECT ... FROM t AS a WHERE p`
  - `UPDATE fkNc AS a SET r = e WHERE p'`, with a predicate `p'` on the
    child

The alias `a` is the table name or the alias of the oracle SELECT. Thus
the predicate keeps its names. A subquery in the predicate reads `t`, which
the test statement does not change.

The table names are `fkNp`, `fkNc`, `fkNps` and `fkNcs`. `N` comes from
`Mutator::gen_id_name`, so the names are new in each test case.

Each oracle SELECT makes four tables. With the default
`SQLRIGHT_SELECT_COUNT` (10), a test case makes 40 tables. Thus an FKEY
campaign uses a lower count, for example 3.

## Rules against false reports

1. Key types. For a key, "equal" must mean "the same stored value". The
   generator uses only these key types: integer types, `text`, `varchar`,
   `boolean`, `date`, `time`, `timestamp`, `timestamptz`, `uuid` and
   `bytea`. It does not use `numeric` (`1.0` and `1.00` are equal),
   floating point (`-0.0` and `0.0`), `interval` (`1 day` and `24 hours`),
   `jsonb`, `char(n)`, `citext`, or a column with a COLLATE clause.
2. One declared type for the parent key and the child key. In SQLite mode,
   both sides then have the same affinity, and `ps.k = cs.r` finds the
   rows that the FK lookup finds. The model puts `ps.k` on the left, so the
   collation of the parent column applies, as in SQLite.
3. A valid start state. The child rows come only from parent keys or NULL.
4. Small tables. The `LIMIT` keeps each state below
   `shape::MAX_COMPARED_ROWS` (2000 rows).
5. A CASCADE chain. If an UPDATE moves the key `a` to `b` and the key `b`
   to `c`, a cascade can move a child from `a` to `c`. The UNIQUE check
   prevents this in both frontends: `a` cannot become `b` while `b`
   exists. The model still counts the new keys that are also old keys
   (`model:ambiguous`). When the count is not zero, the verdict is Error.
6. Functions with changing results. The engine already skips test cases
   that call them (`is_non_deterministic`).
7. Stored values. The harness prints the stored value of a custom type: a
   `date` prints as a number of days. The real pair and the shadow pair
   print the same way, so the comparison is correct. The reports are
   harder to read. The oracle can select `CAST(k AS text)` for the
   reports.
8. Errors in the model. Every model statement runs on the same rows as the
   real statement. Thus an error that the data causes (a unique violation,
   a NOT NULL child key with SET NULL, a division by zero in `p`) occurs
   in block 1 too, and the verdict is Error.

## Twin runs

FKEY can use two runs, as INDEX does (`mul_run_num` returns 2). Run 1
changes only the physical layout:

- An index on the child key in run 0, and no index in run 1. turso then
  finds the child rows with an index search in one run and with a table
  scan in the other.
- A PRIMARY KEY in run 0, and a UNIQUE constraint in run 1.
- In SQLite mode, `k INTEGER PRIMARY KEY` (the rowid) in one run.

Each run is compared with its model. Then run 0 is compared with run 1:
the same error class in block 2 and the same state in block 3. This second
comparison needs no model, so it also finds bugs when the model returns
Error. FKEY reads the outputs of the runs from `AllCompRes::v_res_str`.

## PostgreSQL and SQLite

### The harness

The harness gets two variables:

- `SQLRIGHT_FOREIGN_KEYS=1` turns FK enforcement on
  (`conn.inner().set_foreign_keys_enabled(true)`). tursopg has no SQL
  statement for this.
- `SQLRIGHT_DIALECT=sqlite` opens the database with
  `turso_sqlite::SqliteDialect` and runs the statements on a
  `turso_core::Connection`.

Both modes split the test case with `turso_pg::split_statements`, because
the test cases are PostgreSQL syntax. The prototype split the SQLite input
at line ends. It then ran only the first statement of each line and showed
two false differences.

### One grammar

The engine parses every test case again with the PostgreSQL grammar. Thus
the forms of both modes must parse as PostgreSQL. The forms use only
statements that both frontends accept: `CREATE TABLE` with column and table
FKs, `INSERT ... SELECT ... ON CONFLICT DO NOTHING`, `UPDATE` and `DELETE`
with an alias, `IS DISTINCT FROM`, `NOT EXISTS`, and scalar subqueries in
`SET`. The example and the model cases of this document gave the same
result in both frontends.

In SQLite mode, many seeds fail, because they use PostgreSQL types,
casts and functions that SQLite does not have. The oracle needs only the
base table `t` and its rows. A filter script runs each seed with the
SQLite harness and keeps the seeds whose `CREATE TABLE` and `INSERT`
statements succeed.

### Rules that differ

- RESTRICT. SQLite checks each row at once. PostgreSQL checks at the end of
  the statement, but it does not accept a key that exists again. For one
  FK and one statement, both give the RESTRICT count rule. The table of
  the model section shows this.
- The order of actions when two or more FKs use one parent. turso has two
  dialect hooks: `foreign_key_order` (SQLite: newest FK first, PostgreSQL:
  oldest first) and `checks_restrict_before_actions` (PostgreSQL only).
  Scenarios with several FKs need a model for each dialect (phase 3).
- Deferred FKs. Only SQLite mode can test them: tursopg refuses
  `DEFERRABLE` with SQLSTATE 0A000. The test statement runs between
  `BEGIN` and `COMMIT`, and `COMMIT` must fail when the orphan count is
  more than zero. In SQLite, a failed `COMMIT` keeps the transaction open.
  Thus the form ends with `ROLLBACK`, and FKEY ignores the error of the
  `ROLLBACK` after a good `COMMIT`.
- FK forms that tursopg refuses with 0A000: `DEFERRABLE`, `MATCH FULL`,
  `NOT VALID`, `SET NULL (columns)`, and a key in another column order
  than its UNIQUE constraint. PostgreSQL mode does not make them.
- Only PostgreSQL mode can test `ALTER TABLE ... ADD FOREIGN KEY`. It must
  fail when an orphan exists.

### SQLite through the turso differential fuzzer

The turso differential fuzzer compares turso with real SQLite. Real SQLite
is a model that needs no SQL emulation, and the fuzzer can use SQLite
syntax that the PostgreSQL grammar does not have: `PRAGMA
defer_foreign_keys`, `INSERT OR REPLACE` on a parent, and `DROP TABLE` of
a parent. FK scenarios in that fuzzer are a change in the turso
repository, not in SQLRight.

## What FKEY covers in turso

The FK code is in `core/translate/fkeys.rs`. FKEY reaches these parts:

- The checks of a parent DELETE and UPDATE (NO ACTION with the violation
  counter, RESTRICT)
- The action programs (`generate_fk_action_stmt`): CASCADE, SET NULL and
  SET DEFAULT
- The test for a key change on UPDATE (`IS` semantics)
- The checks of a child INSERT and UPDATE
- The child search with an index and with a table scan (twin runs)
- Keys of two columns, the column order, and MATCH SIMPLE with NULL
- The stored key of a custom type (`child_key_takes_parent_stored_key`):
  this is where finding 25 occurs
- The dialect hooks for the order of FKs (phase 3)

## Prototype results

The prototype is a small binary that links turso like the harness. It
runs a file with FK enforcement on, in PostgreSQL mode or in SQLite mode.

FK actions in tursopg by key type, for a key with one child row:

| Key type | ON DELETE SET NULL, ON DELETE CASCADE, ON UPDATE CASCADE | ON DELETE NO ACTION |
|---|---|---|
| `int`, `text`, `varchar(5)`, `numeric`, `float8`, `bool`, `interval`, `uuid`, `bytea`, `jsonb` | Correct | Correct FK error |
| `date` | `invalid input syntax for type date: "7305"` | Correct FK error |
| `time` | `invalid input syntax for type time: "36000000000"` | Correct FK error |
| `timestamp`, `timestamptz` | `date/time field value out of range: "631188000000000"` | Correct FK error |

Three model cases with `int` keys also ran in both frontends: ON UPDATE
CASCADE, ON DELETE SET DEFAULT with a default that is not a parent key,
and ON UPDATE RESTRICT with a key that moves. The verdict was Pass in each
frontend. The SET DEFAULT case showed finding 27: tursopg gives the SQLite
error text when the DELETE removes two or more parent rows.

## Implementation plan

### Phase 1: the oracle with one FK

1. In the harness, add `SQLRIGHT_FOREIGN_KEYS` and `SQLRIGHT_DIALECT`.
2. Move `tables_of`, `Column` and `group_of` from `lateral.rs` to a shared
   module.
3. Add `crates/sqlright-oracle/src/fkey.rs` with the generator, the four
   forms and the verdict rules. Add `FKEY` to `oracle_by_name` and
   `ORACLE_NAMES`.
4. Add unit tests: the forms parse, and the verdict rules give the
   expected result on the outputs of this document (Fail for tursopg, Pass
   for the SQLite frontend).
5. Validate the model with real databases. Run a sample of FKEY test cases
   on PostgreSQL 16 (in this sandbox) and on SQLite 3.53.1 (with Python).
   Each test case must pass there. A failure there is a bug in the model.
6. Add the seed filter for SQLite mode.
7. Update `AGENTS.md`: the oracle table, the variables, and this
   document.

### Phase 2: more scenarios

- Twin runs
- Keys of two columns and the column order
- Test statements on the child
- `ALTER TABLE ... ADD FOREIGN KEY` (PostgreSQL mode)
- `INSERT ... ON CONFLICT DO UPDATE` that changes a parent key

### Phase 3: several FKs

- Two children of one parent, a chain of three tables, and an FK from a
  table to itself
- A model for each dialect that obeys `foreign_key_order` and
  `checks_restrict_before_actions`
- Deferred FKs (SQLite mode)

## Open decisions

1. FK enforcement for the other oracles. With `SQLRIGHT_FOREIGN_KEYS=1`
   in all campaigns, NOREC, TLP and the other oracles also run the FK code
   when they write. But the seeds with orphan rows then insert fewer rows,
   and finding 25 makes many statements fail.
2. The SQLite frontend through SQLRight (this design), through the turso
   differential fuzzer, or both.
3. Issues for findings 25, 26 and 27.
