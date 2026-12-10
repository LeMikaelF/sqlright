# FKEY: an oracle for foreign keys

Status: phase 1 is implemented in `crates/sqlright-oracle/src/fkey.rs`.
Three parts of phase 2 are implemented too: keys of two columns, test
statements on the child, and `ON CONFLICT DO UPDATE` on the parent. Twin
runs, `ALTER TABLE ... ADD FOREIGN KEY` and several FKs are not
implemented. "Changes in the implementation" lists
where the code differs from the first design. The examples ran on turso
commit c868177, the submodule commit.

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
INSERT INTO fk0ps SELECT v0.c1, v0.c2, v0.c3 FROM v0 WHERE v0.c2 IS NOT NULL LIMIT 50 ON CONFLICT DO NOTHING;
INSERT INTO fk0cs SELECT v1.c4, v1.c5 FROM v1
  WHERE v1.c4 IS NULL OR EXISTS (SELECT 1 FROM fk0ps WHERE fk0ps.c2 = v1.c4) LIMIT 50;
INSERT INTO fk0p SELECT * FROM fk0ps;
INSERT INTO fk0c SELECT * FROM fk0cs;
SELECT 'setup', (SELECT count(*) FROM fk0p), (SELECT count(*) FROM fk0ps),
  (SELECT count(*) FROM fk0c), (SELECT count(*) FROM fk0cs);
SELECT 'p', c1, c2, c3, c1 IS NULL, c2 IS NULL, c3 IS NULL FROM fk0p;
SELECT 'c', r0, n0, r0 IS NULL, n0 IS NULL FROM fk0c;
```

The shadow pair is filled first. Then the real pair gets a copy of the
shadow rows. If turso refuses a valid real row, the `setup` row shows it:
the real pair has fewer rows than the shadow pair.

Form 1 is the model:

```sql
UPDATE fk0cs SET r0 = NULL
  WHERE EXISTS (SELECT 1 FROM fk0ps AS v0 WHERE (v0.c1 > 1) AND v0.c2 = fk0cs.r0);
DELETE FROM fk0ps AS v0 WHERE v0.c1 > 1;
SELECT 'model:orphans', count(*) FROM fk0cs
  WHERE fk0cs.r0 IS NOT NULL AND NOT EXISTS (SELECT 1 FROM fk0ps WHERE fk0ps.c2 = fk0cs.r0);
SELECT 'p', c1, c2, c3, c1 IS NULL, c2 IS NULL, c3 IS NULL FROM fk0ps;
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
p|1|2020-01-01|a|0|0|0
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
| 0 | Create the real pair and the shadow pair. Fill the shadow pair. Copy the shadow rows into the real pair. Count the rows of the four tables. Select the real rows. | The counts and the real state before the test statement |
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

Before these rules, FKEY reads the `setup` row of block 0. When the real
pair and the shadow pair do not have the same numbers of rows, the
verdict is Fail: turso refused a row that obeys the FK. There is one
exception. When block 0 also holds an error that is not an FK error, the
verdict is Error (rule 10 of "Rules against false reports"). When the
counts are equal, an error before the `setup` row does not stop the
comparison (also rule 10).

The verdict is also Error in these cases:

- Block 1 or 3 holds an error.
- Block 0 holds an error after the `setup` row.
- Block 0 holds an error and has no `setup` row.
- The `model:ambiguous` count is more than zero.
- A state has more than 2000 rows.

The report has a note for each oracle SELECT that gives the rule of its
verdict.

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

The child rows of the changed parents (`rows` in the table that follows)
are the rows that obey this condition:
`EXISTS (SELECT 1 FROM ps AS v0 WHERE (p) AND v0.k = cs.r)`. For an
UPDATE, only the parents whose key changes count, so the condition also
has `v0.k IS DISTINCT FROM (e)`. A key of two columns compares each
column. The model uses `EXISTS` and not `IN`, because `IN` cannot compare
two columns in both frontends, and because `IN` with a NULL is not false.
In SQLite mode, `e` is `1` or `0` in place of `TRUE` or `FALSE` (see
"Rules that differ").

The model uses the ON DELETE action for a DELETE and the ON UPDATE action
for an UPDATE:

| Action | Model statement before the test statement | The real statement must fail when |
|---|---|---|
| NO ACTION | None | The orphan count is more than zero |
| RESTRICT | None | The RESTRICT count is more than zero |
| CASCADE on DELETE | `DELETE FROM cs WHERE rows` | The orphan count is more than zero (not expected) |
| CASCADE on UPDATE | `UPDATE cs SET r = (SELECT e FROM ps AS v0 WHERE v0.k = cs.r) WHERE rows` | The orphan count is more than zero (not expected) |
| SET NULL | `UPDATE cs SET r = NULL WHERE rows` | The orphan count is more than zero (not expected) |
| SET DEFAULT | `UPDATE cs SET r = <default> WHERE rows` | The orphan count is more than zero: the default is not a parent key |

For CASCADE on UPDATE, a constant `e` is written as it is, without the
subquery. In PostgreSQL, the subquery gives the type `text` to a string
literal, and `text` does not go into a `date` column.

The orphan count comes after the test statement:
`SELECT count(*) FROM cs WHERE r IS NOT NULL AND NOT EXISTS (SELECT 1 FROM ps WHERE ps.k = cs.r)`.
For a key of two columns, a child row is an orphan only when all its key
columns are NOT NULL (MATCH SIMPLE).

The RESTRICT count comes before the model changes a row:
`SELECT count(*) FROM cs WHERE rows`.

A test statement on the child (`INSERT INTO c ...` or `UPDATE c SET r = ...`)
runs on the shadow child too. The real statement must fail when the orphan
count is more than zero.

An UPSERT on the parent (`INSERT INTO p AS a (k) VALUES (x) ON CONFLICT
(k) DO UPDATE SET ...`) changes the parent row whose key is `x`, or it
inserts a new parent row. Thus its model is the model of an UPDATE with
the filter `a.k = x` in place of `p`. The shadow parent has the same
UNIQUE key, so the same UPSERT runs on it after the model statement.
turso compiles DO UPDATE with its own copy of the UPDATE code (turso
issue #11167), and FKEY tests the FK part of that copy.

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
the declared types from the instantiation context, with the code that
LATERAL also uses (`tables_of` in `schema.rs`). FKEY does not use a table
when a column has no declared type, or when a column has the name of a
child column (`r0`, `r1`, `n0`). It does not use a predicate that names a
system column (rule 9).

The generator makes these choices with the random generator of the
mutator:

- The parent: all columns of `t`, with the declared types of `t`. All
  columns are necessary because the predicate can name any of them. In
  PostgreSQL mode, a `serial` column becomes the integer type of the same
  size (`smallserial` becomes `smallint`, `serial` becomes `int`,
  `bigserial` becomes `bigint`). A `serial` column gets its DEFAULT from a
  sequence of its own table. The setup adds the extra rows to the shadow
  parent only, so the two sequences differ. Then an UPSERT that adds a
  row gets two different values.
- The parent key: one column, or two columns, of a key type (see the
  next section). It is a PRIMARY KEY or a UNIQUE constraint.
- The parent rows: `INSERT INTO fkNps SELECT ... FROM t WHERE k IS NOT NULL
  LIMIT 50 ON CONFLICT DO NOTHING`. Each key value of `t` gets one parent
  row. With a UNIQUE key, the filter is sometimes `TRUE`, so parent rows
  with a NULL key stay.
- The extra rows, in three scenarios of four: three parent rows with
  fixed key values (`1`, `'a'`, `'2020-01-01'`, a UUID, and more, one list
  for each key type) or literals of the test case, and four child rows. Two
  children have the first key, one child has the second key, and one child
  has a NULL key. The other columns of an extra row are NULL or their
  default. Many test cases have empty tables, and without these rows the
  test statement then changes no row. A fourth fixed key value, the fresh
  key, is in no extra row.
- The child key: the same declared type as the parent key, with the type
  modifiers. A key of two columns can name the parent columns in another
  order than the table. The UNIQUE constraint and the FK then use the
  same order.
- The child payload: one column `n0`, or none. The names of the child
  columns (`r0`, `r1`, `n0`) are not names of parent columns, so the
  predicate cannot read them in a subquery.
- The child rows: from `t` itself (each parent key gets children) or from
  another table with a column of the same key type. The filter
  `r IS NULL OR EXISTS (SELECT 1 FROM fkNps WHERE fkNps.k = r)` makes the
  start state valid. A parent key can have several children, and a child
  key can be NULL.
- The actions: ON DELETE and ON UPDATE, each one of NO ACTION, RESTRICT,
  CASCADE, SET NULL and SET DEFAULT. If the test case has a literal of
  the key type, half of the scenarios give the child key a DEFAULT clause
  with this literal. Without a DEFAULT clause, the default is NULL. In
  PostgreSQL mode, a key of type `date`, `time`, `timestamp` or
  `timestamptz` gets only NO ACTION and RESTRICT. tursopg fails every
  other action on such a key (finding 25).
- `ON ... NO ACTION` written out, or left to the default. The parent key
  and the FK as column constraints or as table constraints. The parent
  columns named in the FK, or left out with a PRIMARY KEY.
- An index on the child key, or no index.
- The WHERE clause of the test statement: `p`, or with extra rows, also
  `a.k = <key of an extra row>` or `(p) OR a.k = <key of an extra row>`.
  The predicate `p` seldom selects an extra row, because its other columns
  are NULL.
- The test statement, one of:
  - `DELETE FROM fkNp AS a WHERE p`
  - `UPDATE fkNp AS a SET k = e WHERE p`. The new key `e` is another
    column of the same type, the key itself, or the key plus or minus one.
    It can also be NULL (UNIQUE key only), the fresh key, the key of an
    extra row, or a literal of the test case. Sometimes the SET clause
    also sets a column that is not a key, or only such a column.
  - `INSERT INTO fkNp AS a (k) VALUES (x) ON CONFLICT (k) DO UPDATE SET
    k = e`, with the SET clause of the UPDATE. The key `x` is the key of
    an extra row, which conflicts with a parent row, or the fresh key or
    a literal, which usually makes a new parent row.
  - `INSERT INTO fkNc (r0) SELECT ... FROM t AS a WHERE p`
  - `INSERT INTO fkNc (r0) VALUES ...` with keys of extra rows, the fresh
    key and NULL
  - `UPDATE fkNc AS fkNa SET r0 = e WHERE f`, with a filter `f` on the
    child: `TRUE`, `r0 IS NULL`, `r0 IS NOT NULL`, or the children of the
    parents that `p` selects

The alias `a` is the table name or the alias of the oracle SELECT. Thus
the predicate keeps its names. A subquery in the predicate reads `t`, which
the test statement does not change.

The table names are `fkNp`, `fkNc`, `fkNps` and `fkNcs`. In the code, the
prefix `fkN` is `fk<N>x<R>`. `N` comes from `Mutator::gen_id_name`, and
`R` is a random number from 0 to 9999. The mutator learns table names
from the queue. Thus a statement of the test case can name an FKEY table
of an earlier test case, as in `REFERENCES fk53p (c2)`. SQLite accepts
this name before the table exists. Then that FK also checks the real
parent, but not the shadow parent. The random part makes such a match
rare.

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
9. System columns. In PostgreSQL, the FK check locks the parent row, and
   the lock writes `xmax`. Thus `xmax` of a real parent row and of its
   shadow row are different. FKEY does not use a predicate that names
   `xmin`, `xmax`, `cmin`, `cmax`, `ctid` or `tableoid`. It also does not
   use `oid`, `rowid` or `_rowid_`. tursopg reads these names as the
   rowid, but PostgreSQL has no such column, so PostgreSQL cannot
   validate the model. Also, the copy into the real parent has no ORDER
   BY, thus the rowids of the two parents are not certain to be the same.
10. A failed setup statement. An INSERT into the shadow parent can fail on
    an error that is not an FK error. An example is a domain whose
    default fails its own CHECK. The shadow child then gets rows without
    a parent, and the copy of these rows into the real child must fail.
    The setup counts are then different, but turso is correct. Thus the
    verdict is Error, not Fail, when block 0 holds such an error.
    When the counts are equal, the two pairs hold the same rows, because
    the real pair gets its rows from the shadow pair. Then FKEY ignores
    the errors before the `setup` row. Usually these errors come from the
    copy from the base table: the mutator changes the `CREATE TABLE`
    statements of the seed, and many of them fail. The base table then
    does not exist, and the pairs hold only the extra rows.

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
  `turso_core::Connection`. This database has no custom types: the SQLite
  frontend does not open a database with the custom types flag.

`sqlright run`, `replay` and `minimize` set `SQLRIGHT_FOREIGN_KEYS=1` for
FKEY only. `SQLRIGHT_DIALECT` goes from the environment of `sqlright` to
the mutator, which makes the forms for the mode, and to the harness.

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

In SQLite mode, many statements of the seeds fail, because they use
PostgreSQL types, casts and functions that SQLite does not have. The
oracle needs only the base table `t` and its rows. `sqlright seeds` with
`SQLRIGHT_DIALECT=sqlite` runs the seeds on the SQLite frontend and keeps
the statements that it accepts. From the two corpora, it makes 3,605 seed
files.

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
- In PostgreSQL mode, the setup starts with `RESET ROLE`. 350 of the
  5,487 PostgreSQL seeds run `SET ROLE` with a role that cannot create
  tables in `public`. Without `RESET ROLE`, FKEY cannot make its tables
  after such a statement, and each pair gives Error.
- SQLite reads `x IS NOT TRUE` and `x IS NOT FALSE` as truth tests, not
  as comparisons of two values. A `BOOLEAN` column of SQLite can hold
  any value, for example 4. `4 IS NOT TRUE` is false, but an UPDATE to
  `TRUE` changes the key 4 to 1, and the ON UPDATE action starts. Thus,
  in SQLite mode, the model writes a new key `TRUE` or `FALSE` as `1` or
  `0` in `v0.k IS DISTINCT FROM (e)`. These are the values of the two
  keywords in SQLite. In PostgreSQL, a `boolean` key holds only true,
  false or NULL.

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

## Validation

A bug in the model or in the generator gives a false Fail. To find these
bugs, the FKEY test cases also ran on two reference databases:
PostgreSQL 16.15 for PostgreSQL mode, and SQLite 3.53.1 for SQLite mode.
A small Python harness runs each statement on the reference database and
prints the output format of the turso harness. `sqlright replay` then
gives the verdict. A Fail on a reference database is a bug in FKEY.

The last sample used 150 random seeds of each mode. `sqlright mutate
--oracle FKEY --selects 3 --count 30` made the test cases. The table
gives the verdict of each test case:

| Mode | Test cases | Database | Pass | Error | Fail |
|---|---|---|---|---|---|
| PostgreSQL | 1,615 | tursopg | 1,167 | 448 | 0 |
| PostgreSQL | 1,615 | PostgreSQL 16.15 | 1,085 | 530 | 0 |
| SQLite | 2,530 | turso SQLite frontend | 2,302 | 228 | 0 |
| SQLite | 2,530 | SQLite 3.53.1 | 2,308 | 222 | 0 |

Most Error verdicts come from the seeds. On tursopg, the Error test cases
have 1,244 oracle SELECTs that were not compared. The first error of 418
of them is `no such table`: the base table of the seed does not exist.
Other first errors are `no schema has been selected to create in` (150)
and `permission denied for schema public` (67): the seed changes the
search path or the role, and FKEY cannot make its tables. 80 come from a
tursopg problem: a column DEFAULT that calls `nextval` on a sequence that
does not exist (finding 28 in `turso-bugs.md`). On the turso SQLite
frontend, the first error of 460 of the 607 SELECTs that were not
compared is `no such table`.

In PostgreSQL mode, 84 test cases are Pass on tursopg and Error on
PostgreSQL: PostgreSQL refuses a statement that tursopg accepts. In
SQLite mode, the six test cases that are Error only on turso come from
one seed: turso refuses a generated column that names itself at CREATE
TABLE, and SQLite refuses it only at INSERT.

The test statements of the Pass test cases had these results (one line
for each oracle SELECT):

| Result | PostgreSQL mode | SQLite mode |
|---|---|---|
| An FK error | 448 (14%) | 879 (13%) |
| Child rows changed | 480 (15%) | 1,249 (19%) |
| Only parent rows changed | 100 (3%) | 210 (3%) |
| No change | 1,082 (33%) | 2,591 (40%) |
| Not compared (Error) | 1,193 (36%) | 1,609 (25%) |
| Total | 3,303 | 6,538 |

The samples caused these changes in FKEY:

- The extra rows with fixed keys. Before them, most test statements
  changed no row, because many test cases have empty tables.
- A key literal obeys the length limit of a `varchar(n)` key and the
  range of a `smallint` or `int` key.
- A failed setup statement that is not an FK error gives Error, not
  Fail (rule 10). The cause was a domain whose default fails its own
  CHECK, and a domain over an enum (turso issue #13395).
- A predicate that reads `xmax` is not used (rule 9).
- An array of a type with parameters, for example `VARCHAR(3)[]`, is not
  a key. Before the fix, FKEY used it as a `varchar` key, and the setup
  failed.

In an earlier sample, 34 Fail verdicts on PostgreSQL came from a bug of
the Python harness: it printed a `bytea` value in another format than the
turso harness.

The UPSERT test statement had a sample of its own: 200 seeds of each
mode, 20 test cases for each seed, and only the test cases with an
UPSERT. The four runs gave no Fail:

| Mode | Test cases | Database | Pass | Error | Fail |
|---|---|---|---|---|---|
| PostgreSQL | 535 | tursopg | 427 | 108 | 0 |
| PostgreSQL | 535 | PostgreSQL 16.15 | 419 | 116 | 0 |
| SQLite | 741 | turso SQLite frontend | 687 | 54 | 0 |
| SQLite | 741 | SQLite 3.53.1 | 687 | 54 | 0 |

Before the change for `serial` columns, three test cases of this sample
were Fail on tursopg and on PostgreSQL 16. Two other Fail verdicts on
PostgreSQL 16 came from the Python harness: it printed a `bytea[]` value
with a memory address.

After the UPSERT and the random part of the table names, a last sample
had all test statement kinds: 200 other seeds of each mode, and 20 test
cases for each seed. The four runs gave no Fail:

| Mode | Test cases | Database | Pass | Error | Fail |
|---|---|---|---|---|---|
| PostgreSQL | 1,383 | tursopg | 1,054 | 329 | 0 |
| PostgreSQL | 1,383 | PostgreSQL 16.15 | 1,043 | 340 | 0 |
| SQLite | 2,051 | turso SQLite frontend | 1,913 | 138 | 0 |
| SQLite | 2,051 | SQLite 3.53.1 | 1,917 | 134 | 0 |

The rule for equal counts (rule 10) had a sample of its own. The sample
had the 300 newest queue entries of each mode in the campaign of
2026-12-09, at 23:45 UTC. The mutator made these test cases, thus many
of their `CREATE TABLE` statements fail. The old build is the build
before the rule. The six runs gave no Fail:

| Mode | Test cases | Database | Build | Pass | Error | Fail |
|---|---|---|---|---|---|---|
| PostgreSQL | 300 | tursopg | old | 204 | 96 | 0 |
| PostgreSQL | 300 | tursopg | new | 274 | 26 | 0 |
| PostgreSQL | 300 | PostgreSQL 16.15 | new | 258 | 42 | 0 |
| SQLite | 300 | turso SQLite frontend | old | 288 | 12 | 0 |
| SQLite | 300 | turso SQLite frontend | new | 298 | 2 | 0 |
| SQLite | 300 | SQLite 3.53.1 | new | 298 | 2 | 0 |

With the new build, FKEY compared 515 of the 864 oracle SELECTs on
tursopg. The old build compared 306. On the turso SQLite frontend, the
new build compared 749 of 832 SELECTs, and the old build 598. On
tursopg, 335 of the 349 SELECTs that the new build did not compare
stopped at an error in the model. Most of these errors come from a
predicate that does not fit its column type, for example `LIKE` on an
`integer` column. 45 come from an INSERT test statement that copies rows
from the base table that does not exist.

The change for `TRUE` and `FALSE` keys in SQLite mode had a SQLite-mode
sample: 200 other seeds and 20 test cases for each seed. In 28 of the
2,063 test cases, the model has a key change to `TRUE` or `FALSE`. The
two runs gave no Fail:

| Mode | Test cases | Database | Pass | Error | Fail |
|---|---|---|---|---|---|
| SQLite | 2,063 | turso SQLite frontend | 2,011 | 52 | 0 |
| SQLite | 2,063 | SQLite 3.53.1 | 2,013 | 50 | 0 |

## Implementation plan

### Phase 1: the oracle with one FK

Done, with the exception of twin runs (phase 2).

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
- Keys of two columns (done) and a key in another column order than its
  UNIQUE constraint
- Test statements on the child (done)
- `ALTER TABLE ... ADD FOREIGN KEY` (PostgreSQL mode)
- `INSERT ... ON CONFLICT DO UPDATE` that changes a parent key (done)

### Phase 3: several FKs

- Two children of one parent, a chain of three tables, and an FK from a
  table to itself
- A model for each dialect that obeys `foreign_key_order` and
  `checks_restrict_before_actions`
- Deferred FKs (SQLite mode)

## Changes in the implementation

The code differs from the first design (commit 3866a6b) in these points:

- Form 0 fills the shadow pair first, and then copies the shadow rows
  into the real pair. The first design filled the real pair first. With
  the new order, a row that turso refuses in the real pair shows in the
  `setup` counts, and the verdict is Fail.
- The model finds the child rows of the changed parents with `EXISTS`,
  not with `IN (old keys)`. `IN` cannot compare keys of two columns in
  both frontends, and `IN` with a NULL is not false.
- For CASCADE on UPDATE, a constant new key goes into the model statement
  without the subquery. In PostgreSQL, the subquery gives the type `text`
  to a string literal.
- Each state row has an `IS NULL` flag for each column, also for the key
  columns.
- The extra rows, the fresh key, the key predicates and the
  `INSERT ... VALUES` test statement are new. Without them, most test
  statements changed no row.
- In PostgreSQL mode, a key of type `date`, `time`, `timestamp` or
  `timestamptz` gets only NO ACTION and RESTRICT (finding 25).
- Rules 9 and 10 of "Rules against false reports" are new.
- The SQLite frontend opens its database without the custom types flag.
- Keys of two columns, test statements on the child and the UPSERT on
  the parent are implemented. The first design put them in phase 2.
- In PostgreSQL mode, a `serial` column of the parent becomes an integer
  column (see "The scenario generator"). The UPSERT validation found
  this problem.
- The table names have a random part. In the campaign of 2026-12-09, a
  test case had `CREATE TABLE v0 (c1 text REFERENCES fk53p (c2) ...)`
  before its forms, and FKEY then made the table `fk53p`. The UPDATE of
  `fk53p` failed with `foreign key mismatch - "v0" referencing "fk53p"`,
  and the UPDATE of the shadow parent did not fail.
- In PostgreSQL mode, the setup starts with `RESET ROLE` (see "Rules that
  differ"). In part 2 of the campaign of 2026-12-09, 44% of the queue of
  one instance had `SET ROLE`, and these test cases gave only Error.
- An error before the `setup` row does not stop the comparison when the
  counts are equal (rule 10). In part 4 of the campaign of 2026-12-09,
  half of the test cases of one PostgreSQL instance gave Error. In most
  of them, the copy from a base table that the test case did not create
  failed.
- In SQLite mode, the model writes a new key `TRUE` or `FALSE` as `1` or
  `0` (see "Rules that differ"). In part 5 of the campaign of
  2026-12-09, a `BOOLEAN` key 4 and an UPDATE to `TRUE` with ON UPDATE
  CASCADE gave a false Fail on turso and on SQLite 3.53.1.
- A predicate that names `oid`, `rowid` or `_rowid_` is not used (rule
  9). In part 5 of the campaign of 2026-12-09, the test statement
  `DELETE ... WHERE oid IN ('1', 92.843183)` gave a Fail on tursopg
  through finding 31, and PostgreSQL 16 refused `oid`.

## Open decisions

1. FK enforcement for the other oracles. With `SQLRIGHT_FOREIGN_KEYS=1`
   in all campaigns, NOREC, TLP and the other oracles also run the FK code
   when they write. But the seeds with orphan rows then insert fewer rows,
   and finding 25 makes many statements fail.
2. The SQLite frontend through SQLRight (this design), through the turso
   differential fuzzer, or both.

The issues for findings 26 to 32 are filed. `docs/turso-bugs.md` gives the
link of each issue. Finding 25 is not reported, by decision.
