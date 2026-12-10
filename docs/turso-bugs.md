# turso bugs found with SQLRight

Findings from running the SQLRight rewrite against tursopg (the PostgreSQL
frontend of turso). The turso version is the submodule commit in this
repository. Each entry has a minimal SQL reproducer. Run a reproducer with:

```bash
printf '<sql>' > repro.sql
crates/sqlright-harness-tursopg/target/release/sqlright-harness-tursopg --replay repro.sql
```

SQLRight does not fix turso bugs. Issues were opened on 2026-11-04 for the
findings that no existing issue covered: #11385 (finding 1), #11386
(finding 4), #11387 (findings 2, 3 and 5 together) and #11388 (finding 6).

## 1. Crash: extension aggregate in a GROUP BY query

`percentile_cont` (an extension aggregate) inside a `GROUP BY` query
panics with a slice index error in `core/ext/function.rs`
(`ExtFunc::step_aggregate`, the `Self::Aggregate` branch):

```sql
CREATE TABLE t(a float8);
INSERT INTO t VALUES (0.5);
SELECT percentile_cont(a, a) FROM t GROUP BY a;
```

```text
thread 'main' panicked at core/ext/function.rs:111:45:
range end index 16 out of range for slice of length 15
```

The index numbers in the message change with the program. The same query
without `GROUP BY` returns `0.5`. `SELECT percentile_cont(0.5, a) FROM t
GROUP BY a` panics too, so the crash needs the extension aggregate and a
`GROUP BY`, not two column arguments. The register range of the aggregate
arguments (`registers[start_reg..start_reg + aggregate.argc]`) goes past
the end of the register file in the grouped path.

Issue: https://github.com/tursodatabase/turso/issues/11385

Found by: the AFL++ dry run on a seed from the PostgreSQL regression test
`aggregates.sql` (the original statement is
`select p, percentile_cont(p,p) from generate_series(1,5) x, (values (0::float8),(0.1),...) v(p) group by p order by p;`).

## 2. WHERE accepts a non-boolean expression

PostgreSQL rejects a WHERE expression that is not boolean
(`argument of WHERE must be type boolean, not type integer`). tursopg
accepts it and treats the value like SQLite does: zero and NULL are false,
everything else is true.

```sql
CREATE TABLE t (c1 INT);
INSERT INTO t VALUES (1), (2), (3), (0), (NULL);
SELECT count(*) FROM t WHERE c1;      -- tursopg: 3      PostgreSQL: error
SELECT count(*) FROM t WHERE 2.5;     -- tursopg: 5      PostgreSQL: error
SELECT count(*) FROM t WHERE 'abc';   -- tursopg: 0      PostgreSQL: error
SELECT NOT 5, CASE WHEN 5 THEN 'yes' ELSE 'no' END;   -- tursopg: 0 yes   PostgreSQL: error
```

Found by: the NoREC oracle. The first campaign reported this more than 800
times because one library statement had the predicate below (bug 3), and
`SUM((pred)::INT)` summed the integer values while `WHERE pred` counted
the rows. The NoREC rewrite now uses `CASE WHEN`, so the oracle no longer
depends on strict boolean typing.

Issue: https://github.com/tursodatabase/turso/issues/11387 (with findings 3 and 5)

## 3. Bit shift with an array operand is accepted

PostgreSQL has no `integer << integer[]` operator. tursopg evaluates it
and returns the left operand, as if the array were 0.

```sql
SELECT 5 << ARRAY[1, 2];                                        -- tursopg: 5   PostgreSQL: error
SELECT 5 << array_cat(ARRAY[[2, 4], [4, 10]], ARRAY[1, 2]);     -- tursopg: 5   PostgreSQL: error
```

Found by: the NoREC oracle (see bug 2).

Issue: https://github.com/tursodatabase/turso/issues/11387 (with findings 2 and 5).
Related: https://github.com/tursodatabase/turso/issues/11368 covers `+`, `-` and `*` on arrays.

## 4. Index lookup and expression disagree on a `date` primary key

An integer inserted into a `date` column is stored as the date of that
Julian day. After that, `WHERE c1 = 0` finds the row through the primary
key index, but the same comparison is false when it is evaluated as an
expression. Without the index the count is 0.

```sql
CREATE TABLE v0 (c1 date PRIMARY KEY);
INSERT INTO v0 VALUES (0);
SELECT c1, c1 = 0 FROM v0;             -- -4713-11-24 0      (the comparison is false)
SELECT count(*) FROM v0 WHERE c1 = 0;  -- 1                  (the index finds the row)
CREATE TABLE v1 (c1 date);
INSERT INTO v1 VALUES (0);
SELECT count(*) FROM v1 WHERE c1 = 0;  -- 0                  (no index: consistent with the expression)
```

The same happens with a `UNIQUE` index instead of the primary key. The
same happens with a `time` column: `INSERT INTO v0 VALUES (0)` stores
`12:00:00`, `c1 = 0` is false as an expression, and the index finds the
row (12-hour campaign, round 12h-b, NoREC). A `timestamptz` column
with an index does the same: `INSERT INTO t VALUES (2)` stores
`-4713-11-26 12:00:00`, `c = '2'` is false as an expression, and
`WHERE c = '2'` finds the row only through the index (round 12h-b, INDEX).
A `jsonb` primary key does the same: after `INSERT INTO t VALUES (1), (2), (6)`,
`WHERE c = 6` counts 1 row and `WHERE NOT (c = 6)` counts 3 rows, so
`sum(c)` over the TLP partitions is 15 instead of 9 (round 12h-b, TLP). With a
valid date (`INSERT INTO v0 VALUES ('2024-01-02')`) both forms agree.
PostgreSQL rejects the insert (`column "c1" is of type date but expression
is of type integer`), so the first problem is the accepted insert; given
the accepted row, the index and the expression must still agree.

Related: with the index, `WHERE c1 = 'abc'` fails with `invalid date
value`; without the index the same query returns 0 rows.

Found by: the NoREC oracle, round 3 (the only report of that round that
was not a transaction-marker false positive).

Variant, found by the EET oracle in the campaign of 2026-11-05: a plain
`timestamp` column with a normal (not unique) index and an integer
constant. `INSERT INTO v0 VALUES (1601)` stores `-4708-04-12 12:00:00`.
Then `WHERE c2 = 1601` finds the row only through `CREATE INDEX ON v0 (c2)`,
and `SELECT c2 = 1601` is false. The variant is a comment on issue 11386:
https://github.com/tursodatabase/turso/issues/11386#issuecomment-6653231258

Issue: https://github.com/tursodatabase/turso/issues/11386.
Related: https://github.com/tursodatabase/turso/issues/11011 (the `c1 = 'abc'` case) and
https://github.com/tursodatabase/turso/issues/11314 (tracking issue for comparisons and index lookups).

## 5. A column that is neither grouped nor aggregated is accepted with GROUP BY

PostgreSQL rejects a select target that is not in the GROUP BY clause and
not inside an aggregate (`column "v4.c6" must appear in the GROUP BY
clause or be used in an aggregate function`). tursopg accepts it and
returns the value of one row of the group, like SQLite does. Which row
depends on the plan: the same query with a different WHERE clause gives
another value for the same group.

```sql
CREATE TABLE v4 (c5 INT, c6 INT);
INSERT INTO v4 VALUES (1, 10), (2, 20), (2, 30), (2, 40), (5, 50);
SELECT c6 FROM v4 GROUP BY c5;                        -- tursopg: 10 20 50        PostgreSQL: error
SELECT c6 FROM v4 WHERE NOT (c6 = 30) GROUP BY c5;    -- tursopg: 10 20 50
SELECT c6 FROM v4 WHERE c6 = 30 GROUP BY c5;          -- tursopg: 30
```

Found by: the TLP oracle, round 4 (two reports). The TLP oracle now takes
a grouped SELECT only when its target is one of the GROUP BY expressions.

Issue: https://github.com/tursodatabase/turso/issues/11387 (with findings 2 and 3).
Related: https://github.com/tursodatabase/turso/issues/5709 asks for an option that enforces this.

## 6. avg() over integers returns double precision

PostgreSQL computes `avg` over `integer` or `bigint` as `numeric`, so the
result is exact. tursopg returns a double, which loses digits above 2^53.

```sql
CREATE TABLE t (c bigint);
INSERT INTO t VALUES (-2773227799603160576), (-2773227799603160576);
SELECT avg(c) FROM t;             -- tursopg: -2.77322779960316e+18    PostgreSQL: -2773227799603160576.00000000000000000000
SELECT sum(c) / count(c) FROM t;  -- tursopg: -2773227799603160576
```

Found by: the TLP oracle, round 5 (90 reports with the same two-way
print of one value). The TLP aggregate comparison now compares numbers
with a relative tolerance.

Issue: https://github.com/tursodatabase/turso/issues/11388.
Related: https://github.com/tursodatabase/turso/issues/9605 covers `sum()` and `avg()` of `numeric(p,s)` columns.

## 7. Crash: extension aggregate in a WHERE clause

An extension aggregate (`percentile_cont`, `median`, `stddev`) in a
WHERE clause panics. A built-in aggregate in the same place gives an
error. The planner does not reject the extension aggregate, so the
program calls it as a scalar function.

```sql
CREATE TABLE t (a INTEGER);
INSERT INTO t VALUES (1);
SELECT a FROM t WHERE median(a) = 1;
```

```text
thread 'main' panicked at core/ext/function.rs:91:18:
internal error: entered unreachable code: aggregate called in scalar context
```

The panic is in `ExtFunc::call_scalar`, called from `op_function`.
`SELECT a FROM t WHERE sum(a) = 1` gives `misuse of aggregate function sum()`.
`SELECT 1 WHERE percentile_cont(0.5, 1) = 1` panics too, so a table is
not necessary.

Expected PostgreSQL behavior: the error `aggregate functions are not
allowed in WHERE`.

This is not finding 1. Finding 1 is a slice index panic in
`ExtFunc::step_aggregate` with GROUP BY.

Found by: the NoREC oracle, 12-hour campaign. AFL++ saved it as a crash
after 88 seconds (`SELECT count(*) FROM v0 WHERE c1 @> percentile_cont(c2, c1)`).
The LATERAL oracle found it again in the campaign of 2026-11-05.

Issue: https://github.com/tursodatabase/turso/issues/11395

## 8. ON CONFLICT DO UPDATE SET is not checked on a table without an index

An unknown column in the SET list of `ON CONFLICT DO UPDATE` gives an
error only when the table has an index. On a table without an index,
the statement inserts the row. Thus a `CREATE INDEX` changes whether
an insert succeeds.

```sql
CREATE TABLE t (a INTEGER, b INTEGER);
INSERT INTO t VALUES (6, 7) ON CONFLICT DO UPDATE SET nosuch = t.a;   -- tursopg: inserts the row
SELECT count(*) FROM t;                                               -- tursopg: 1
CREATE TABLE u (a INTEGER, b INTEGER);
CREATE INDEX ub ON u (b);
INSERT INTO u VALUES (6, 7) ON CONFLICT DO UPDATE SET nosuch = u.a;   -- tursopg: ERROR:  no such column: nosuch
SELECT count(*) FROM u;                                               -- tursopg: 0
```

A table with a primary key gives the error too. tursopg also accepts
`ON CONFLICT DO UPDATE` without a conflict target.

Expected PostgreSQL behavior: both inserts fail. Without a conflict
target, the error is `ON CONFLICT DO UPDATE requires inference
specification or constraint name`. With a target, an unknown column
gives `column "nosuch" of relation "t" does not exist`.

SQLite 3.53.1 inserts the row when the index is not unique, and fails
only with a unique index. A non-unique index cannot cause a conflict, so
SQLite does not compile the DO UPDATE branch. Issue #10393 (fixed by
#10639, included in ff97c22) made turso compile the branch only when a
constraint check can jump to it. But `build_constraints_to_check` in
`core/translate/insert.rs` adds every index, also the non-unique ones.
The INDEX campaign of 2026-11-05 found the same difference again after
3 minutes.

Issue: https://github.com/tursodatabase/turso/issues/11407

Found by: the INDEX oracle, 12-hour campaign (the row counts of the run
with indexes and the run without indexes were different).

## 9. A partial index with an invalid literal makes every insert fail

tursopg accepts a partial index whose predicate compares a `numeric`
column with a string that is not a number. Then every insert into the
table fails. Without the index, the same insert succeeds.

```sql
CREATE TABLE t (c NUMERIC(10, 1));
CREATE INDEX i ON t (c) WHERE c > 'x';     -- tursopg: accepted
INSERT INTO t VALUES (1.2);                -- tursopg: ERROR:  invalid input syntax for type numeric: "x"
SELECT count(*) FROM t;                    -- tursopg: 0 (1 without the index)
```

The same index on an `integer` column does not block the insert.

Expected PostgreSQL behavior: `CREATE INDEX` fails with
`invalid input syntax for type numeric: "x"`, because PostgreSQL converts
the literal when it makes the index.

Found by: the INDEX oracle, 12-hour campaign (one of three reports with
the index rows `1.2` and `1.25`).

## 10. A very large numeric scale makes an insert run for minutes

tursopg accepts any precision and scale in `NUMERIC(p, s)`. An insert
into such a column takes time that increases with the square of the scale.

```sql
CREATE TABLE t (c NUMERIC(852292321, 852292321));   -- tursopg: accepted
INSERT INTO t VALUES (0.5);                          -- tursopg: does not stop in 60 seconds
```

Measured times for `INSERT INTO t VALUES (0.5)`: 2.0 seconds for a
scale of 1,000,000, 7.4 seconds for 2,000,000 and 30 seconds for
4,000,000. The harness has no time limit of its own, so AFL++ saves the
test case as a hang.

Expected PostgreSQL behavior: `CREATE TABLE` fails with
`NUMERIC precision 852292321 must be between 1 and 1000`.

Found by: the INDEX instance of the 12-hour campaign, as an AFL++ hang
(`default/hangs/`).

## 11. A bare column in a HAVING query without GROUP BY is NULL after a table scan

A query with an aggregate in HAVING and no GROUP BY treats the whole
table as one group. A column that is not inside an aggregate is NULL
in that query when the plan scans the table. With a rowid lookup, the
same column has the value of the row. Thus a WHERE clause that is true
for every row changes the result.

```sql
CREATE TABLE t (a INT);
INSERT INTO t VALUES (5);
SELECT a, a IS NULL FROM t HAVING sum(a) > 0;                    -- tursopg: NULL 1
SELECT a, a IS NULL FROM t WHERE oid = 1 HAVING sum(a) > 0;      -- tursopg: 5 0
SELECT count(*) FROM t HAVING sum(a) > 0 AND a > 0;              -- tursopg: no row
SELECT count(*) FROM t WHERE oid = 1 HAVING sum(a) > 0 AND a > 0; -- tursopg: 1
```

`SELECT a, sum(a) FROM t` without HAVING returns `5 5`. With
`GROUP BY 'x'` the HAVING query returns `5` too. Thus only the path
without GROUP BY loses the column value. A possible cause (not examined
in the turso code): the scan cursor is past the last row when the
program reads the column.

Expected PostgreSQL behavior: all four queries fail with
`column "t.a" must appear in the GROUP BY clause or be used in an
aggregate function`. Finding 5 is the same missing check for GROUP BY.
Given the accepted query, the two plans must still agree. SQLite 3.53.1
rejects the first query with `HAVING clause on a non-aggregate query`.

Found by: the TLP oracle, 12-hour campaign, round 12h-b
(`SELECT * FROM v0 HAVING sum(c2) > v0.c2 * 'c'` against its partition on `oid = 1`).

## 12. Crash: make_date with a very large day number

`make_date` and `make_timestamp` panic when the day number moves the
date past the range of the `chrono` date type.

```sql
SELECT make_date(1, 4, 1453556443);
```

```text
thread 'main' panicked at chrono-0.4.42/src/naive/datetime/mod.rs:1635:38:
`NaiveDateTime + TimeDelta` overflowed
```

The panic comes from `dt += d` in `Time::time_date`
(`core/time/internal.rs:249`), called from `time_date_internal`
(`core/time/mod.rs:194`). The code makes sure that the day count fits
in a `chrono::Duration` (`try_days`), but it does not use a checked
addition. A day number of 3,000,000 does not panic.
`SELECT make_timestamp(2024, 1, 1453556443, 0, 0, 0)` panics the same way.

Expected PostgreSQL behavior: the error
`date field value out of range: 1-04-1453556443`.

Found by: the INDEX instance of the 12-hour campaign, round 12h-b, as
an AFL++ crash (`SELECT make_date(TRUE, 4, 1453556443) FROM (VALUES ...)`).

## 13. make_date returns a blob

In PostgreSQL, `make_date(2024, 1, 1)` returns the date `2024-01-01`.
In tursopg, the name resolves to the function of the turso time
extension, which returns its own binary time value.

```sql
SELECT make_date(2024, 1, 1);           -- tursopg: 13 bytes of binary data   PostgreSQL: 2024-01-01
SELECT typeof(make_date(2024, 1, 1));   -- tursopg: blob
```

Expected PostgreSQL behavior: a value of type `date`.

Found by: the reduction of finding 12.

## 14. Crash: stack overflow on a nested CTE with the same name

A CTE that defines an inner CTE with the same name, and reads it
through a subquery, makes the planner recurse until the stack
overflows.

```sql
WITH t AS (WITH t AS (SELECT 7) SELECT * FROM (SELECT * FROM t))
SELECT * FROM (SELECT * FROM t);
```

```text
thread 'main' has overflowed its stack
fatal runtime error: stack overflow, aborting
```

The stack repeats `prepare_select_plan` (`core/translate/select.rs:174`),
`parse_from` (`core/translate/planner.rs:2489`) and `parse_table`
(`core/translate/planner.rs:2086`, the CTE branch). Thus the `t` in the
inner subquery refers to the outer CTE again, not to the inner one.
Without one of the two subqueries the query returns `7`:
`WITH t AS (WITH t AS (SELECT 7) SELECT * FROM t) SELECT * FROM (SELECT * FROM t)`.

Expected behavior: the result `7`. PostgreSQL gives it, and SQLite
3.53.1 gives it too. The planner is in `core/`, so the SQLite frontend
can have the same crash (not examined).

Found by: the NoREC instance of the 12-hour campaign, round 12h-b, as
an AFL++ crash (an `INSERT INTO v0 WITH x AS (... WITH x AS (...) ...)`
statement with four levels of CTEs named `x`).

## 15. Crash: ALTER TABLE DROP on a table that has only a table constraint

tursopg rejects `CREATE TABLE t ()`, but it accepts a table that has
only a table constraint and no columns. Then `ALTER TABLE ... DROP`
fails an assertion.

```sql
CREATE TABLE t (CONSTRAINT x CHECK (1 > 0));   -- tursopg: accepted, a table with no columns
ALTER TABLE t DROP c;
```

```text
thread 'main' panicked at core/translate/alter.rs:893:13:
assertion `left != right` failed: btree.columns().len() != 0
```

The assertion is in the `DropColumn` branch of the ALTER TABLE
translation ("Tables always have at least one column"). The same table
with `FOREIGN KEY (x) REFERENCES t` is accepted too, although the
column `x` does not exist. `SELECT count(*) FROM t` returns `0`.

A related error message is wrong: for `CREATE TABLE t (a int)`,
`ALTER TABLE t DROP c` gives `cannot drop column "c": no other columns exist`.

Expected PostgreSQL behavior: PostgreSQL permits a table with no
columns, so `CREATE TABLE` succeeds. Then `ALTER TABLE t DROP c` fails
with `column "c" of relation "t" does not exist`. For the foreign key
form, `CREATE TABLE` fails with
`column "x" referenced in foreign key constraint does not exist`.

Found by: the NoREC instance of the 12-hour campaign, round 12h-b, as
an AFL++ crash (`CREATE TABLE v0 (CONSTRAINT x FOREIGN KEY (x, x) REFERENCES v0 ...)`
and `ALTER TABLE v0 DROP c`).

## 16. Crash: a VALUES row with more values than the table has columns

tursopg compares only the first row of a multi-row `VALUES` list with
the column count. A shorter row takes the missing values from the row
before it. A longer row loses its extra values. A row with many extra
values writes past the register file and panics.

```sql
CREATE TABLE t (a INT, b INT);
INSERT INTO t VALUES (1, 2), (3);                       -- tursopg: stores 3 2
INSERT INTO t VALUES (1, 2), (3, 4, 5, 6, 7, 8, 9);     -- tursopg: panics
```

```text
thread 'main' panicked at core/vdbe/execute.rs:5910:5:
index out of bounds: the len is 9 but the index is 9
```

The instruction that panics changes with the type of the extra value:
`op_integer` (line 5910), `op_real` (line 6227) or `op_string8`
(line 6257).

Expected PostgreSQL behavior: the error
`VALUES lists must all be the same length`.

Issue: https://github.com/tursodatabase/turso/issues/11403 (it existed
before this campaign).

Found by: the NoREC instance of the campaign of 2026-11-05, as two
AFL++ crashes after 21 minutes.

## 17. An integer expression compared with a string literal is never equal

A bare integer column compared with a string literal works: tursopg
converts the literal to the type of the column. An integer expression
(`a + 0`, `abs(a)`, `CASE WHEN TRUE THEN a END`) compared with the same
literal uses the SQLite type order instead. An integer is always less
than a text, so `=`, `>=`, `IN` and `BETWEEN` are false and `<` is true.

```sql
CREATE TABLE t (a INT);
INSERT INTO t VALUES (1), (3);
SELECT a FROM t WHERE a >= '1';                           -- 1, 3
SELECT a FROM t WHERE (a + 0) >= '1';                     -- no row
SELECT a FROM t WHERE CASE WHEN TRUE THEN a END = '3';    -- no row
SELECT a, (a + 0) >= '1', -a < '0' FROM t;                -- 1 0 1 and 3 0 1
```

A `FLOAT8` or `TEXT` column does not show the problem, and
`(a + 0) >= '1'::int` works.

Expected PostgreSQL behavior: the untyped literal takes the type of the
other operand, so every query returns both rows.

The same happens with other column types and literals. A `polygon`
column compared with the integer `0` is true for a polygon row
(PostgreSQL has no such operator), and the wrapped column is false:

```sql
CREATE TABLE v0 (c1 int4, c3 polygon);
INSERT INTO v0 VALUES (1, '(3.0,1.0),(4.0,2.0)'::polygon);
SELECT count(*) FROM v0 WHERE c3 = 0;                            -- 1
SELECT count(*) FROM v0 WHERE (CASE WHEN TRUE THEN c3 END) = 0;  -- 0
```

Found by: the EET oracle, in the first minutes of the 12-hour campaign
of 2026-11-05 (every report that wrapped an operand of a comparison in
`CASE WHEN ... END`). The EET oracle now leaves every operand of a
comparison alone, with a comment that names the issue, so that the
campaign can find other problems.

Issue: https://github.com/tursodatabase/turso/issues/11415

## 18. Crash: CREATE TABLE with 8 array dimensions

A column type with 8 `[]` panics in `CREATE TABLE`. A type with 7 `[]`
works. The panic also occurs with a domain as the base type.

```sql
CREATE TABLE v3 (c4 INT[][][][][][][][]);
```

```text
thread 'main' panicked at core/schema.rs:10746:13:
array dimensions must be <= 7
```

The call path is `apply_written_type`, then `set_array_dimensions`.

Expected PostgreSQL behavior: PostgreSQL does not use the number of
dimensions of a declared column type, so the statement works. If turso
keeps a limit of 7, it must return an error and not panic.

Related: https://github.com/tursodatabase/turso/issues/10851 (the same
limit when turso opens a database made by SQLite).

Found by: the DQE oracle, as an AFL++ crash after 30 minutes. The EET
instance found it again (46 crashes in all).

Issue: https://github.com/tursodatabase/turso/issues/11416

## 19. Crash: UPDATE of a primary key column when WHERE names a RETURNING alias

An UPDATE that changes a column of a composite primary key panics when
the WHERE clause uses a name that is only an output alias of RETURNING.

```sql
CREATE TABLE v0 (c1 INT, c2 INT, c3 INT, PRIMARY KEY (c1, c2));
UPDATE v0 SET c1 = 6 WHERE a5 = 2 RETURNING c3 AS a5;
```

```text
thread 'main' panicked at core/translate/expr/translator.rs:2626:33:
column 2 of table t1 is not stored in the index and the table cursor is not open
```

The panic needs all of these: `SET` changes a primary key column, WHERE
uses the alias, and the alias is for a column that is not in the primary
key. It does not occur with `SET c3 = 6`, with `RETURNING c2 AS a5`, with
a table without a primary key, or with a `SELECT`.

Expected PostgreSQL behavior: the error `column "a5" does not exist`.

Found by: the LATERAL oracle, as two AFL++ crashes (the statement is in
the setup of the test case).

Issue: https://github.com/tursodatabase/turso/issues/11421

## 20. A text constant and a `timestamp` column: table scan and index disagree

A `timestamp` column compared with a text constant that has no time part
is false in a table scan and true through an index.

```sql
CREATE TABLE v0 (c2 TIMESTAMP);
INSERT INTO v0 VALUES ('2026-10-08');
SELECT c2 = '2026-10-08' FROM v0;                    -- 0
SELECT c2 = '2026-10-08'::timestamp FROM v0;         -- 1
SELECT count(*) FROM v0 WHERE c2 = '2026-10-08';     -- 0
CREATE INDEX ON v0 (c2);
SELECT count(*) FROM v0 WHERE c2 = '2026-10-08';     -- 1
```

The scan compares the stored text `2026-10-08 00:00:00` with the text of the
constant. Expected PostgreSQL behavior: every query gives 1.

Found by: the EET oracle. A CASE around the predicate turns the index
lookup into an expression, and the two forms return different rows. This
is a variant of an open issue, so it is a comment:
https://github.com/tursodatabase/turso/issues/11011#issuecomment-6655290026

Issue: https://github.com/tursodatabase/turso/issues/11011

## 21. Hang: the query timeout does not stop a slow conversion of a long text to a number

The conversion of a long text to a number takes 20 to 35 ns for each
character. The query timeout of the harness (2 s) does not stop it.

```sql
CREATE TABLE v0 (c1 timestamptz CHECK (repeat('0', 553623198)));
INSERT INTO v0 VALUES ('2000-01-01 00:00:00+00:00');   -- 19.9 s, then "violates check constraint"
SELECT CAST(repeat('0', 200000000) AS int);           -- 4.4 s
SELECT CASE WHEN repeat('0', 200000000) THEN 1 ELSE 2 END;   -- 6.9 s
```

SQLite 3.53.1 does the CAST of 100,000,000 characters in 0.6 s. tursopg
takes 2.3 s. PostgreSQL rejects a text in a CHECK or in a CASE WHEN.

Found by: the NoREC instance of the 2026-11-05 campaign, as an AFL++ hang
(`CHECK (repeat('AAA'::dia, 553623198))`: tursopg casts to the unknown
type `dia` and gets 0, see #10263).

Issue: https://github.com/tursodatabase/turso/issues/11413

## 22. Crash: percentile_disc with a rowid in the fraction

```sql
CREATE TABLE t (a INT);
INSERT INTO t VALUES (1);
SELECT percentile_disc(oid) WITHIN GROUP (ORDER BY a) FROM t;
```

```text
thread 'main' panicked at core/vdbe/builder.rs:2093:32:
Cursor not found: CursorKey { table_reference_id: TableInternalId(1), index: None, is_build: false }
```

`emit_percentile_fraction_check` (`core/translate/main_loop/init.rs`)
rejects a column reference in the fraction, but not a rowid reference
(`oid`, `rowid`). `percentile_cont` panics the same way. PostgreSQL gives
an error (`column "oid" does not exist`).

Found by: the NoREC instance of the 2026-11-05 campaign, as 4 AFL++
crashes (`INSERT INTO v0 SELECT percentile_disc(ARRAY[[..., oid ..., ...]]) WITHIN GROUP (ORDER BY c1) FROM v0`).

Issue: https://github.com/tursodatabase/turso/issues/11424

## 23. Crash: an aggregate argument with an IN subquery over an outer aggregate

```sql
CREATE TABLE t (a int, b int);
INSERT INTO t VALUES (1, 2);
SELECT max(a IN (SELECT sum(b))) FROM t;
```

```text
thread 'main' panicked at core/vdbe/execute.rs:6910:42:
cursor id 0 is None
```

`sum(b)` reads only the outer column, so it belongs to the outer query,
inside `max()`. The seek of the IN subquery (`seek_internal`, the
`IndexKeyUnpacked` branch) reads a cursor that is not open.
`max((SELECT sum(b)))` returns NULL. SQLite gives `misuse of aggregate:
sum()`. PostgreSQL gives `aggregate function calls cannot be nested`.

Found by: the NoREC instance of the 2026-11-05 campaign, as an AFL++ crash
(`INSERT ... RETURNING (SELECT count(*) FILTER (WHERE c3 IN (SELECT sum(c2) ...)) FROM v0, LATERAL (...))`).

Issue: https://github.com/tursodatabase/turso/issues/11456

## 24. Hang: an INSERT with a UNIQUE key on long text values

```sql
CREATE TABLE v0 (c1 text, c2 text, UNIQUE (c2, c1, c2, c1, c1, c2, c1, c2, c2));
INSERT INTO v0 SELECT a, repeat('x', 200000) FROM generate_series(1, 130) a;   -- 40.7 s
```

The time grows faster than linear in the number of rows and in the size of
the values: `UNIQUE (c2, c1, c2)` takes 0.51 s for 32 rows, 1.97 s for 65
and 5.81 s for 130 rows of 200 KB. SQLite 3.53.1 needs 0.07 s. The 2 s
query timeout of the harness does not stop the INSERT when the table has a
UNIQUE or PRIMARY KEY constraint (it stops the INSERT with a non-unique
index). PostgreSQL rejects a column that appears twice in a key and a key
entry of more than about 2.7 KB.

Found by: the NoREC instance of the 2026-11-05 campaign, as 5 AFL++ hangs
(`CONSTRAINT x PRIMARY KEY (c2, c1, c2, ...)` and
`INSERT INTO v0 SELECT a3, repeat('<814 characters>', 250) FROM generate_series(1, 130) a3`).

Issue: https://github.com/tursodatabase/turso/issues/11459

## 25. FK actions fail on a date, time or timestamp key

With foreign key (FK) enforcement on, tursopg cannot do an FK action on a
parent key of type `date`, `time`, `timestamp` or `timestamptz`. The
statement fails with an error that holds the stored value of the key:

```sql
CREATE TABLE p (k date PRIMARY KEY);
CREATE TABLE c (r date REFERENCES p (k) ON DELETE SET NULL, n int);
INSERT INTO p VALUES ('2020-01-01');
INSERT INTO c VALUES ('2020-01-01', 1);
DELETE FROM p WHERE k = '2020-01-01';
```

```text
ERROR:  invalid input syntax for type date: "7305"
```

PostgreSQL 16 deletes the parent row and sets `c.r` to NULL. The SQLite
frontend of turso does the same.

| Key type | Error |
|---|---|
| `date` | `invalid input syntax for type date: "7305"` |
| `time` | `invalid input syntax for type time: "36000000000"` |
| `timestamp`, `timestamptz` | `date/time field value out of range: "631188000000000"` |

ON DELETE CASCADE, ON DELETE SET NULL and ON UPDATE CASCADE fail in the
same way. NO ACTION gives the correct FK error. Keys of type `int`, `text`,
`varchar`, `numeric`, `float8`, `bool`, `interval`, `uuid`, `bytea` and
`jsonb` work. The number in the message is the stored form of the old key
(days or microseconds since 2000-01-01). The action statement
(`generate_fk_action_stmt` in `core/translate/fkeys.rs`) gets the old key
as a parameter. The error shows that this stored form goes to the input
function of the type.

The harness cannot run this reproducer. It keeps FK enforcement off, and
tursopg has no SQL statement that turns it on. Run the reproducer on a
connection with `set_foreign_keys_enabled(true)`. The FKEY design
(`docs/fk-oracle.md`) adds `SQLRIGHT_FOREIGN_KEYS=1` to the harness for
this.

Related: #11364 (a child key of another custom type) and #12158 (tursopg
does no FK action while FK enforcement is off).

Found by: a hand-made FKEY test case (`docs/fk-oracle.md`), turso c868177.

Issue: not filed. We decided not to report this finding.

## 26. Crash: UNIQUE with a system column and another column

```sql
CREATE TABLE v0 (c1 int, c2 int, UNIQUE (c1, xmin));
```

```text
thread 'main' panicked at postgres/frontend/classes.rs:1393:26:
constraint columns exist
```

`UNIQUE (xmin, c1)` panics too. With one column, `UNIQUE (xmin)` gives an
error (`Column xmin not found in table ...`). `PRIMARY KEY (c1, ctid)`
gives an error too. PostgreSQL 16 refuses the statement: `data type xid has
no default operator class for access method "btree"`.
`constraint_index_name` (`postgres/frontend/classes.rs`) expects each
column of a UNIQUE constraint in the table, and the system column is not
there.

Found by: the NoREC instance of the 5-minute check after the update to
c868177, as an AFL++ crash.

Issue: https://github.com/tursodatabase/turso/issues/13550

## 27. ON DELETE SET DEFAULT gives the SQLite error text

```sql
CREATE TABLE p (k int PRIMARY KEY);
CREATE TABLE c (r int DEFAULT 99 REFERENCES p (k) ON DELETE SET DEFAULT, n int);
INSERT INTO p VALUES (1), (2), (3);
INSERT INTO c VALUES (1, 1), (2, 2);
DELETE FROM p WHERE k <= 2;
```

```text
ERROR:  FOREIGN KEY constraint failed
```

The error is correct, because the default 99 is not a parent key. But the
text is the SQLite text. When the action changes one child row, tursopg
gives the PostgreSQL text. The number of child rows decides the text, not
the number of parent rows. ON UPDATE SET DEFAULT gives the same two texts.
PostgreSQL 16 gives this text for the reproducer:

```text
ERROR:  insert or update on table "c" violates foreign key constraint "c_r_fkey"
DETAIL:  Key (r)=(99) is not present in table "p".
```

The reproducer needs FK enforcement on, as finding 25 does.

Found by: a model case of the FKEY design (`docs/fk-oracle.md`), turso
c868177.

Issue: https://github.com/tursodatabase/turso/issues/13551

## 28. A DEFAULT that calls nextval on a missing sequence breaks reads of the column

```sql
CREATE TABLE t1 (a bigint DEFAULT nextval('no_such_seq'), b text);
INSERT INTO t1 (a, b) VALUES (1, 'x');
SELECT a FROM t1;
SELECT b FROM t1;
```

```text
ERROR:  sequence "public.no_such_seq" does not exist
x
```

PostgreSQL 16 refuses the CREATE TABLE: `relation "no_such_seq" does not
exist`. tursopg accepts it, and the INSERT with a value for `a` succeeds.
Then each statement that reads `a` fails: `SELECT a`, `SELECT *` and
`SELECT t1.*`. `UPDATE t1 SET b = 'z'` fails too. `SELECT b` succeeds. A
read of a column does not use its default, so the SELECT must not fail.
A DROP SEQUENCE cannot make this state: tursopg refuses to drop a
sequence that a DEFAULT uses, as PostgreSQL does. Thus the SQL of turso
issue #11569 gives the PostgreSQL error at c868177. `ALTER TABLE ... ADD
COLUMN` refuses a DEFAULT on a missing sequence too.

Found by: the FKEY validation sample (`docs/fk-oracle.md`). The seed
`turso_schema_036` has a DEFAULT on `dc_outside.a_id_seq`, which it does
not create. FKEY copies the rows of the table, so 80 oracle SELECTs were
not compared. turso c868177.

Issue: https://github.com/tursodatabase/turso/issues/13552

## 29. A domain CHECK on an unknown column makes CREATE TABLE report a corrupt database

```sql
CREATE DOMAIN d AS int CHECK (x > 0);
CREATE TABLE t1 (a int, b d);
INSERT INTO t1 VALUES (1, 2);
```

```text
ERROR:  Corrupt database: malformed database schema (t1) - no such column: x
ERROR:  no such table: t1
```

PostgreSQL 16 refuses the CREATE DOMAIN: `column "x" does not exist`. In
a domain CHECK, PostgreSQL permits only `VALUE`. tursopg accepts the
domain. Then the CREATE TABLE fails with a message about a corrupt
database. The database is not corrupt: other tables work after the error.
Turso issue #11441 has the same cause: tursopg does not examine the CHECK
expression at CREATE DOMAIN. In that issue, the CHECK names a column that
the table has, and the CHECK tests that column. This finding is a new
result of the same cause.

Found by: the triage of the FKEY validation sample. turso c868177.

Issue: a comment on #11441,
https://github.com/tursodatabase/turso/issues/11441#issuecomment-7582691189

## 30. Crash: a cast to char(n) with a very large n allocates n bytes

```sql
SELECT CAST('a' AS char(2147483644));
```

```text
memory allocation of 2147483644 bytes failed
```

The process stops with SIGABRT when its memory limit is 4 GB, as in the
campaign. With a limit of 16 GB, the allocation succeeds and the
statement fails with `string or blob too big`. Thus one statement makes
tursopg allocate 2 GB before it examines the length. PostgreSQL 16
refuses the type: `length for type char cannot exceed 10485760`. tursopg
accepts a `char(n)` column with such an `n` too. An INSERT into
`char(2147483644)` stops the process in the same way, and a value in a
`char(20000000)` column takes 20 MB. `varchar(2147483644)` does not pad,
so it has no such problem. Closed issue #11260 was the same problem in
`lpad` and `rpad`: they made the whole string before the length check.

Found by: the FKEY campaign of 2026-12-09, as an AFL++ crash (`sig:06`).
The test case had `CREATE TABLE v34 (..., c37 CHAR (2147483644), ...)`,
and FKEY copied the rows of that table. turso c868177.

Issue: https://github.com/tursodatabase/turso/issues/13553

## 31. A numeric value compared with an `int PRIMARY KEY` column finds the wrong rows

```sql
CREATE TABLE t (c INT PRIMARY KEY);
INSERT INTO t VALUES (1), (2), (3);
SELECT c FROM t WHERE c = 2.0;    -- no row           (PostgreSQL: 2)
SELECT c FROM t WHERE c > 1.5;    -- no row           (PostgreSQL: 2, 3)
SELECT c FROM t WHERE c < 2.5;    -- 1, 2, 3          (PostgreSQL: 1, 2)
SELECT c, c = 2.0 FROM t;         -- only 2 is true   (correct)
DELETE FROM t WHERE c < 2.5;      -- deletes 1, 2, 3  (PostgreSQL: deletes 1, 2)
```

tursopg makes an `int PRIMARY KEY` or `bigint PRIMARY KEY` column a
rowid alias (turso issue #10441). A decimal literal such as `2.0` has
the type `numeric`, and `typeof(2.0)` is `blob` in tursopg. `EXPLAIN`
shows `SEARCH t USING INTEGER PRIMARY KEY (rowid=?)`. Thus the rowid
lookup compares the rowid with a blob. In the SQLite type order, a blob
is greater than every integer. As a result, `=` and `>` find no row and
`<` finds every row. The same comparison as an expression gives the
correct result. Thus an UPDATE or a DELETE with such a comparison
changes the wrong rows: `DELETE FROM t WHERE c < 2.5` deletes row 3, and
`DELETE FROM t WHERE c = 2.0` deletes no row.

A cast to `numeric` has the same effect. `WHERE c = '1'::NUMERIC(2,0)`
finds no row, and `WHERE (c = '1'::NUMERIC(2,0)) OR c = 3` finds only
row 3. PostgreSQL 16 finds row 1 for the first predicate, and rows 1 and
3 for the second. In part 7 of the campaign, three reports had such a
cast.

An IN list with one decimal literal gives the type `numeric` to all its
values. Thus `c IN ('2', 0.5)` finds no row, and `c IN ('2', 7)` finds
row 2. tursopg reads `oid` as the rowid of every table, and `oid IN
('1', 92.843183)` finds no row either. A `UNIQUE` index on an `int`
column and a primary key of two columns give the correct rows. The
SQLite frontend with `INTEGER PRIMARY KEY` and `c = 2.0` gives the
correct rows too.

Found by: the FKEY oracle, in the PostgreSQL instance of the campaign of
2026-12-09, after 40 minutes. The test statement was `UPDATE fk32p AS
v26 SET c27 = 4 WHERE c27 IN (50, '2', 0.129910)`, with `ON UPDATE
CASCADE`. It changed no row of the parent. The model reads the same
predicate in an `EXISTS` subquery, so it changed the children of parent
2. In part 3 of the campaign, `DELETE ... WHERE (c6 > 1 AND c6 <
4.585444) OR c6 = 3` also deleted parent 10. In part 5, the predicate
`oid IN ('1', 92.843183)` gave a report in the same way. PostgreSQL has
no `oid` column, so FKEY no longer uses this predicate. turso c868177.

Issue: https://github.com/tursodatabase/turso/issues/13554. Related:
#10441 and #9593 (numeric comparisons).

## 32. Crash: a domain CHECK with a qualified column name panics in a cast

```sql
CREATE DOMAIN d AS int CHECK (x.x > 0);
SELECT CAST(5 AS d);
```

```text
thread 'main' panicked at core/translate/expr/translator.rs:304:13:
internal error: entered unreachable code: Qualified should be resolved to a Column before translation
```

PostgreSQL 16 refuses the CREATE DOMAIN: `missing FROM-clause entry for
table "x"`. tursopg accepts the domain. Then a cast to the domain
panics. An INSERT into a column of type `d[]` panics in the same way.
With a column of type `d`, the CREATE TABLE fails with `Corrupt
database: malformed database schema (t) - no such table: x`, as in
finding 29. With a name that is not qualified (`CHECK (x > 0)`), the
INSERT into a `d[]` column fails with `no such column: x`, and there is
no panic. Turso issue #11441 has the same cause: tursopg does not
examine the CHECK expression at CREATE DOMAIN.

Found by: part 4 of the FKEY campaign of 2026-12-09, as an AFL++ crash.
The test case had three statements: a CREATE DOMAIN with `x . x` in the
CHECK, `CREATE TABLE v0 (c1 posint [ 2 ])` and `INSERT INTO v0 VALUES
(5)`. turso c868177.

Issue: a comment on #11441, because the cause is the same,
https://github.com/tursodatabase/turso/issues/11441#issuecomment-7582691572

## The 12-hour campaign of 2026-11-05: findings and issues

Three `afl-fuzz` instances (NoREC, TLP, INDEX) for 12 hours, turso commit
ff97c22. AFL++ ran 5.2 million test cases, and the oracles compared 4.4
million of them. NoREC, TLP and INDEX each restarted once or twice (see
the changes below), so the numbers add up over all output directories.

| Finding | Issue |
|---|---|
| A text constant is compared as text in a scan and converted in an index search (most NoREC and TLP reports, "class A") | #11011 (comment), finding 20 |
| An integer or number-like constant on a date, time or jsonb key finds a row only through the index ("class B"; a TLP burst of 72 reports on a jsonb primary key) | #11386, finding 4 |
| Extension aggregate in WHERE, VALUES, UPDATE SET, RETURNING or DELETE WHERE panics | #11395, finding 7 |
| make_date panics on extreme arguments | #11398, finding 12 |
| ALTER TABLE DROP on a table with no columns panics | #11402, finding 15 |
| A VALUES row with a different length panics | #11403, finding 16 |
| 8 array dimensions panic in CREATE TABLE, CAST and ALTER TABLE ADD COLUMN | #11416 (comment), finding 18 |
| percentile_disc with a rowid in the fraction panics | #11424, finding 22 (new) |
| An aggregate argument with an IN subquery over an outer aggregate panics | #11456, finding 23 (new) |
| A nested CTE with the same name overflows the stack | #11401, finding 14 |
| LIKE on a long string needs 4 bytes per character and aborts at 4 GB | #11411 |
| A large NUMERIC scale makes an insert run for minutes | #11397, finding 10 |
| A long text converted to a number is slow and the query timeout does not stop it | #11413, finding 21 (new) |
| lpad and rpad are 10 times slower than repeat | #11417 |
| An INSERT with a UNIQUE key on long text values is slow and not stopped by the timeout | #11459, finding 24 (new) |
| An index that PostgreSQL rejects makes every insert fail | #9663 (oid), #11396, #11408 (comment) |
| ON CONFLICT DO UPDATE SET is checked only with an index | #9664, finding 8 |

New issues opened during the campaign: #11413, #11424, #11456, #11459.
Comments with new forms on existing issues: #11011, #11395, #11398,
#11408, #11416, #11459.

### Crash and hang files

All output directories (`work/camp-*` and `work/old-camp-*`). Each crash
file was replayed under `ulimit -v 4000000` (NoREC with the 2 s harness,
TLP and INDEX with `work/target-next` at 250 ms) and grouped by panic
location. Hang files are grouped by the slow statement shape in their text.

| Cause | Issue | Crash files | Hang files |
|---|---|---|---|
| 8 array dimensions (`core/schema.rs:10746`) | #11416 | 144 | |
| Extension aggregate in a scalar context (`core/ext/function.rs:91`) | #11395 | 107 | |
| LIKE on a long string: memory abort at 4 GB | #11411 | 27 | 17 |
| Nested CTE with the same name: stack overflow | #11401 | 18 | |
| Rowid in the percentile fraction (`core/vdbe/builder.rs:2093`) | #11424 | 16 | |
| ALTER TABLE DROP on a table with no columns (`core/translate/alter.rs:893`) | #11402 | 4 | |
| make_date on extreme arguments (`core/time/internal.rs:219`, chrono `datetime/mod.rs:1635`) | #11398 | 5 | |
| VALUES row with a different length (`core/vdbe/execute.rs:6257`) | #11403 | 2 | |
| IN subquery over an outer aggregate (`core/vdbe/execute.rs:6910`) | #11456 | 1 | |
| Large NUMERIC scale | #11397 | | 65 |
| Long text converted to a number (CHECK or CASE WHEN on repeat or lpad) | #11413 | | 6 |
| lpad or rpad with a large length | #11417 | | 6 |
| UNIQUE or PRIMARY KEY with a repeated column on long text | #11459 | | 5 |
| Total | | 324 | 99 |

### Reports

| Oracle | Reports | Classes |
|---|---|---|
| NoREC | 468 | 320 class A (#11011), 148 class B (#11386). All pass without indexes. |
| TLP | 183 | 182 class B (#11386, mostly jsonb, time and timestamp keys), 1 SQLRight false positive (marker text; fixed on main by 3f6b925) |
| INDEX | 223 | 197 #11396, 15 #9663, 7 #11408, 1 #9664, 1 class B (#11386), 1 SQLRight false positive (marker text), 1 PostgreSQL-compatible behavior (`bool(jsonb)` index) |

### SQLRight changes during the campaign

- The harness reads the statement timeout from `SQLRIGHT_STMT_TIMEOUT_MS`.
  TLP and INDEX ran with 250 ms after their restarts, and NoREC after its
  restart. No report changed between 250 ms and 2000 ms.
- Two oracle changes of this campaign are on `main` in another form: the
  result marker statements of queue entries stay out of the mutation
  library (3f6b925), and NoREC does not take `SELECT ... INTO` (1f49938).
  The `INTO` pair only gave an oracle error, never a report, so that change
  saves test cases and does not fix a false positive.

## The FKEY campaign of 2026-12-09

Three `afl-fuzz` instances with the FKEY oracle for 12 hours, from 20:40
UTC on 2026-12-09 to 08:40 UTC on 2026-12-10, turso commit c868177. Two
instances ran in PostgreSQL mode (tursopg), and one instance ran in
SQLite mode (the SQLite frontend of turso, `SQLRIGHT_DIALECT=sqlite`).
All instances ran with FK enforcement on (`SQLRIGHT_FOREIGN_KEYS=1`).
PostgreSQL mode started from `work/seeds` (5,487 files). SQLite mode
started from `work/seeds-sqlite` (3,605 files): the same two corpora,
filtered to the statements that the SQLite frontend accepts.

The campaign found one logic bug, finding 31: a numeric value compared
with an `int PRIMARY KEY` column finds the wrong rows. It also found two
crashes, findings 30 and 32. Finding 26, a crash that the 5-minute check
found before the campaign, gave most crash files. The SQLite instance
found no turso bug. Each other report came from a SQLRight false
positive, and the oracle changes during the campaign fixed them.

After each oracle change, the instances started again from the seeds in
new output directories. Thus the numbers add up over all output
directories.

| Part | Time (UTC) | SQLRight build | Directories | Why the part ended |
|---|---|---|---|---|
| 1 | 20:40 to 21:36 | 95af6fa | `camp-fkey`, `camp-pg2-fkey`, `camp-sqlite-fkey` | The UPSERT test statement (883d743) and the random table names (5cbdc80) |
| 2 | 21:37 to 22:13 | 5cbdc80 | `camp-b-fkey`, `camp-b-pg2-fkey` | `RESET ROLE` at the start of the setup (6e97d03) |
| 2 | 21:37 to 23:07 | 5cbdc80 | `camp-b-sqlite-fkey` | The container restarted. |
| 3 | 22:13 to 23:08 | 6e97d03 | `camp-c-fkey`, `camp-c-pg2-fkey` | The container restarted. |
| 4 | 23:10 to 23:46 | a2601d9 (the oracle of 6e97d03) | `camp-d-fkey`, `camp-d-pg2-fkey`, `camp-d-sqlite-fkey` | The rule for equal setup counts (824bcbc) |
| 5 | 23:47 to 04:12 | 824bcbc | `camp-e-fkey`, `camp-e-pg2-fkey` | Predicates on `oid` spread in the queues (746168e) |
| 5 | 23:47 to 02:44 | 824bcbc | `camp-e-sqlite-fkey` | TRUE and FALSE keys in the SQLite model (8dac40d) |
| 6 | 02:44 to 08:40 | 8dac40d | `camp-f-sqlite-fkey` | The end of the campaign |
| 7 | 04:13 to 08:40 | 746168e | `camp-g-fkey`, `camp-g-pg2-fkey` | The end of the campaign |

| Part | Directory | Mode | Run time | Runs | Checked | Pass | Fail | Error | Crash files |
|---|---|---|---|---|---|---|---|---|---|
| 1 | `camp-fkey` | PostgreSQL | 0.9 h | 42,510 | 25,194 | 15,509 | 0 | 9,626 | 282 |
| 1 | `camp-pg2-fkey` | PostgreSQL | 0.9 h | 40,867 | 24,708 | 18,542 | 10 | 6,083 | 3 |
| 1 | `camp-sqlite-fkey` | SQLite | 0.9 h | 92,982 | 72,803 | 65,050 | 1 | 7,193 | 0 |
| 2 | `camp-b-fkey` | PostgreSQL | 0.6 h | 36,329 | 22,969 | 11,701 | 0 | 11,215 | 1 |
| 2 | `camp-b-pg2-fkey` | PostgreSQL | 0.6 h | 45,792 | 33,642 | 6,157 | 1 | 27,408 | 0 |
| 2 | `camp-b-sqlite-fkey` | SQLite | 1.5 h | 145,099 | 123,199 | 106,047 | 0 | 14,982 | 0 |
| 3 | `camp-c-fkey` | PostgreSQL | 0.9 h | 70,542 | 50,691 | 6,319 | 0 | 43,683 | 109 |
| 3 | `camp-c-pg2-fkey` | PostgreSQL | 0.9 h | 46,586 | 28,922 | 16,602 | 7 | 12,259 | 198 |
| 4 | `camp-d-fkey` | PostgreSQL | 0.6 h | 28,728 | 15,646 | 8,043 | 0 | 7,565 | 136 |
| 4 | `camp-d-pg2-fkey` | PostgreSQL | 0.6 h | 19,887 | 8,594 | 6,372 | 0 | 2,191 | 439 |
| 4 | `camp-d-sqlite-fkey` | SQLite | 0.6 h | 61,558 | 44,947 | 38,802 | 0 | 6,070 | 0 |
| 5 | `camp-e-fkey` | PostgreSQL | 4.4 h | 144,037 | 108,949 | 95,158 | 1 | 11,598 | 944 |
| 5 | `camp-e-pg2-fkey` | PostgreSQL | 4.4 h | 187,954 | 153,667 | 121,835 | 6 | 31,401 | 765 |
| 5 | `camp-e-sqlite-fkey` | SQLite | 2.9 h | 257,648 | 228,578 | 217,003 | 1 | 9,186 | 0 |
| 6 | `camp-f-sqlite-fkey` | SQLite | 5.9 h | 429,125 | 394,766 | 372,617 | 0 | 17,444 | 0 |
| 7 | `camp-g-fkey` | PostgreSQL | 4.5 h | 164,553 | 121,745 | 81,318 | 3 | 38,325 | 1,167 |
| 7 | `camp-g-pg2-fkey` | PostgreSQL | 4.5 h | 199,365 | 166,010 | 113,130 | 12 | 51,032 | 242 |
| | Total | PostgreSQL | | 1,027,150 | 760,737 | 500,686 | 40 | 252,386 | 4,286 |
| | Total | SQLite | | 986,412 | 864,293 | 799,519 | 2 | 54,875 | 0 |

"Run time" is the AFL++ `run_time`, and "Runs" is its `execs_done`.
"Checked" counts the test cases that the oracle examined. Pass, Fail and
Error are the verdicts. The oracle skips the other checked test cases,
because they call a function whose result changes between runs, such as
`random()`.

The share of Error verdicts in PostgreSQL mode was 57% in parts 1 to 4
and 16% in part 5. Two oracle changes caused most of this decrease. Many
seeds run `SET ROLE` with a role that cannot create tables (6e97d03).
Many mutated seeds lose the base table that the setup copies from
(824bcbc). In part 7, the share was 31%. The cause of this increase is
not known.

In 300 recent queue entries of part 5 (04:05 UTC), 341 pairs gave Error.
Each of these pairs stopped in the model, because the predicate or the
new value of the test statement is not valid for the pair:

- 178: a value or an operator that PostgreSQL types differently, such as
  `c = 'a'` on a `bool` column or `integer ~~ unknown`.
- 120: a table or a column that the test case did not create. Usually a
  subquery of the predicate reads a table of the seed, or the INSERT test
  statement copies from a base table that does not exist.
- 38: a unique violation, when the UPDATE gives two parent rows the same
  key.
- 5: other errors, such as a NOT NULL violation.

### Reports

| Mode | Reports | Cause |
|---|---|---|
| PostgreSQL | 37 | Finding 31: a decimal literal or a cast to `numeric`, compared with an `int PRIMARY KEY` parent key |
| PostgreSQL | 1 | Finding 31 through `oid`: `oid IN ('1', 92.843183)` |
| PostgreSQL | 2 | SQLRight false positives: a predicate on `oid` found different rows in the two parents (fixed by 746168e) |
| SQLite | 1 | SQLRight false positive: a parent name that the mutator learned from the queue (fixed by 5cbdc80) |
| SQLite | 1 | SQLRight false positive: a truth test on a `BOOLEAN` key 4 (fixed by 8dac40d) |

Each finding 31 report was replayed on PostgreSQL 16.15 with the same
forms. In 26 of the 37 reports, the pair that failed on
tursopg gives Pass on PostgreSQL 16. In the other 11, the model
UPDATE of the shadow parent fails on PostgreSQL 16 with a duplicate key.
tursopg changes no row there, because of finding 31.

PostgreSQL 16 refuses the three `oid` predicates (`column "oid" does
not exist`). The predicate `oid IN ('1', 92.843183)` is finding 31
again, because tursopg reads `oid` as the rowid. In the other two
reports, `oid = '5'` and `oid = '10'` found different rows in the two
parents. tursopg gives a rowid to each row that `ON CONFLICT DO NOTHING`
skips. Thus in one of them, the shadow parent had the rowids 1, 3 and 5,
and the copy gave the real parent the rowids 1, 2 and 3. The turso
SQLite frontend and SQLite 3.53.1 give no rowid to a skipped row.
746168e leaves out the predicates that name `oid`, `rowid` or `_rowid_`.

### Crash and hang files

Each crash file was replayed under `ulimit -v 4000000` in the mode of its
instance and grouped by the panic location.

| Cause | Finding | Crash files |
|---|---|---|
| UNIQUE with a system column and another column (`postgres/frontend/classes.rs:1393`) | 26 | 4,273 |
| A cast to `char(n)` with a very large `n`: the process stops when it cannot allocate `n` bytes | 30 | 12 |
| A domain CHECK with a qualified column name (`core/translate/expr/translator.rs:304`) | 32 | 1 |
| Total | | 4,286 |

7 of the 12 finding 30 files give no panic under 4 GB. They stop with
the same allocation error under `ulimit -v 2500000`. All crash files come
from PostgreSQL mode. No instance saved a hang file.

### Queue scans

At 03:05 UTC, every queue entry of part 5 in PostgreSQL mode ran again
with FKEY (28,578 entries). 3 gave Fail, and each has the same content
as a reported test case. 23,927 queue entries of SQLite mode ran again
with the oracle of 8dac40d, and none gave Fail. In a sample of 800 queue
entries of PostgreSQL mode, FKEY gave a verdict for 1,248 pairs: 578
Pass with the same rows, 129 Pass with the predicted FK error, 541 Error
and no Fail. The samples had all six kinds of test statement and all 25
pairs of ON DELETE and ON UPDATE actions.

### SQLRight changes during the campaign

- 883d743: FKEY has an UPSERT test statement on the parent. turso
  compiles `ON CONFLICT DO UPDATE` with its own copy of the UPDATE code
  (turso issue 11167). A `serial` parent column becomes the integer
  type of the same size, so that the two parents give an added row the
  same key.
- 5cbdc80: the FKEY table names have a random part. A test case of part
  1 named the FKEY parent in a REFERENCES clause before the forms,
  because the mutator learned the name from the queue.
- 6e97d03: in PostgreSQL mode, the setup starts with `RESET ROLE`. 350
  of the 5,487 seeds run `SET ROLE` with a role that cannot create
  tables.
- 824bcbc: FKEY ignores the errors before the `setup` row when the setup
  counts are equal. The real pair gets its rows from the shadow pair,
  thus equal counts show that the two pairs hold the same rows.
- 8dac40d: in SQLite mode, the model writes a new key TRUE or FALSE as 1
  or 0. SQLite reads `k IS DISTINCT FROM (TRUE)` as a truth test.
- 746168e: FKEY leaves out the predicates that name `oid`, `rowid` or
  `_rowid_`. In part 5, such predicates went from 0.4% of the first 2,000
  queue entries to 5% to 8% of the recent ones. The SQLite instance of
  part 6 did not change, because the SQLite frontend gives no rowid to a
  skipped row.

## Campaign log

tursopg at submodule commit ff97c22, 4 cores, one `afl-fuzz` instance per
oracle. Seeds: the SQLRight PostgreSQL corpus and turso's `pg-sqltests`,
filtered to statements tursopg accepts (`sqlright seeds --harness`). The
mutation library is the same set.

| Round | Oracle | Runs | Reports | What they were |
|---|---|---|---|---|
| 1 | NoREC | 10k | 813 | all `WHERE c1 << array_cat(...)`: finding 3 plus finding 2, through the `(pred)::INT` rewrite |
| 1 | TLP | 16k | 244 | all window functions taken for aggregates (SQLRight bug) |
| 2 | NoREC | 13k | 126 | all `count(*) FILTER (...)` (SQLRight bug) |
| 2 | TLP | 11k | 0 | |
| 3 | NoREC | 51k | 6 | 5 lost result markers after a failed statement in a transaction block (SQLRight bug), 1 real: finding 4 |
| 3 | TLP | 13k | 0 | |
| 4 | TLP | 14k | 2 | both a grouped SELECT with an ungrouped target: finding 5 |
| 5 | TLP | 5k | 108 | all `avg(bigint)` printed as a double against an integer: finding 6 |
| 4 | NoREC | 161k | 0 | 108,809 test cases, 96,545 comparable pairs, no failure (60 min, seeds without transaction statements, harness prints the markers) |
| 6 | TLP | 65k | 0 | 25,130 test cases, 20,365 comparable pairs, no failure (50 min) |
| 1 | INDEX | 52k | 0 | 23,199 multi-run test cases, 19,976 comparable blocks, no failure, no crash, no hang (120 min) |

The INDEX oracle ran once for two hours with the first harness build. The
NoREC and TLP rounds after the first used the harness that prints the
result markers itself and the seeds without transaction statements.
