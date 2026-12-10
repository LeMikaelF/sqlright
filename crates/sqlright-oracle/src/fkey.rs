//! The FKEY oracle: the foreign key (FK) code of turso must change the
//! same rows as plain SQL that does the same work.
//!
//! The oracle takes `SELECT ... FROM t [AS a] WHERE p`. From `t` and the
//! other tables of the test case, it makes two pairs of tables. Each pair
//! has a parent and a child. The real pair has an FK from the child to
//! the parent. The shadow pair has the same columns, keys and defaults,
//! but no FK. A test statement with the predicate `p` runs on the real
//! pair, for example `DELETE FROM fk0p AS a WHERE p`. turso must then do
//! the FK work: an action on the child rows (CASCADE, SET NULL, SET
//! DEFAULT), or an FK error. On the shadow pair, plain UPDATE and DELETE
//! statements do the same work. This is the model. The model does not use
//! the FK code, so a bug in the FK code makes the two pairs different.
//!
//! The oracle returns four forms. A form holds several statements:
//!
//! 0. Make the two pairs, fill the shadow pair, copy it into the real
//!    pair, and select the real rows.
//! 1. The model: the counts that tell if the real statement must fail,
//!    the shadow statements, and the shadow rows.
//! 2. The test statement on the real pair.
//! 3. Select the real rows again.
//!
//! The harness must run with FK enforcement on (`SQLRIGHT_FOREIGN_KEYS=1`).
//! `docs/fk-oracle.md` gives the design and the verdict rules.

use sqlright_ir::{IrId, IrTree};
use sqlright_mutator::fix::FixContext;
use sqlright_mutator::oracle::{AllCompRes, CompRes, OraCompRes, Oracle};
use sqlright_mutator::rng::Rng;
use sqlright_mutator::Mutator;
use sqlright_pg_parser::parse_query;

use crate::schema::{tables_of, Column, Table};
use crate::shape::{
    is_plain_select_on_one_table, same_rows, single_table, where_expr, MAX_COMPARED_ROWS,
    ONE_TABLE_TEMPLATES,
};

/// The frontend of turso that runs the test cases.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    /// tursopg, the PostgreSQL frontend.
    Postgres,
    /// The SQLite frontend.
    Sqlite,
}

impl Dialect {
    /// `SQLRIGHT_DIALECT=sqlite` selects the SQLite frontend. Any other
    /// value, or no value, selects tursopg. The harness reads the same
    /// variable.
    pub fn from_env() -> Dialect {
        match std::env::var("SQLRIGHT_DIALECT") {
            Ok(v) if v.eq_ignore_ascii_case("sqlite") => Dialect::Sqlite,
            _ => Dialect::Postgres,
        }
    }
}

pub struct Fkey {
    dialect: Dialect,
}

impl Fkey {
    pub fn new(dialect: Dialect) -> Fkey {
        Fkey { dialect }
    }
}

/// The number of forms of each oracle SELECT.
const FORM_COUNT: usize = 4;

/// The most rows that the setup copies into the parent and into the
/// child. Small tables keep the states below `MAX_COMPARED_ROWS`.
const MAX_ROWS: usize = 50;

/// The first word of an FK error, in lowercase. tursopg, PostgreSQL and
/// SQLite all write it. The SQLite schema error `foreign key mismatch`
/// does not hold it.
const FK_ERROR_TEXT: &str = "foreign key constraint";

impl Oracle for Fkey {
    fn oracle_type(&self) -> &'static str {
        "FKEY"
    }

    fn template_select_stmt(&self, mutator: &mut Mutator) -> String {
        ONE_TABLE_TEMPLATES[mutator.rng.rand_int(ONE_TABLE_TEMPLATES.len())].to_string()
    }

    fn is_oracle_select_stmt(&self, t: &mut IrTree, stmt: IrId) -> bool {
        is_plain_select_on_one_table(t, stmt)
    }

    fn post_fix_transform_select_stmt(
        &self,
        mutator: &mut Mutator,
        t: &mut IrTree,
        stmt: IrId,
        _run: usize,
    ) -> Vec<IrTree> {
        t.get_mut(stmt).parent = None;
        if !is_plain_select_on_one_table(t, stmt) {
            return Vec::new();
        }
        let Some(texts) = self.forms_text(mutator, t, stmt) else {
            return Vec::new();
        };
        let mut forms = Vec::new();
        for text in texts {
            // A form is a list of statements: the parser reads it as one
            // tree, and the printer writes it back as one form.
            let Some(q) = parse_query(&format!("{text};")) else {
                return Vec::new();
            };
            forms.push(q.tree.extract(q.root));
        }
        forms
    }

    fn compare_results(&self, all: &mut AllCompRes) {
        // The blocks with an error are the word `Error` in `all.v_res`.
        // FKEY needs the error text, so it reads the raw output.
        let blocks = raw_blocks(&all.res_str);
        all.v_res.clear();
        for (index, setup) in blocks[0].iter().enumerate() {
            let mut res = CompRes::default();
            let others: Vec<Option<&Vec<String>>> =
                blocks[1..].iter().map(|b| b.get(index)).collect();
            let (verdict, note) = match others[..] {
                [Some(model), Some(test), Some(after)] => {
                    res.res_str_1 = model.join("\n");
                    res.res_str_2 = test.join("\n");
                    res.res_str_3 = after.join("\n");
                    judge([setup, model, test, after])
                }
                _ => (OraCompRes::Error, "a form has no output block"),
            };
            res.res_str_0 = setup.join("\n");
            res.comp_res = verdict;
            res.v_res_str.push(note.to_string());
            all.v_res.push(res);
        }
        all.final_res = Some(
            if all.v_res.iter().any(|r| r.comp_res == OraCompRes::Fail) {
                OraCompRes::Fail
            } else if all.v_res.iter().any(|r| r.comp_res == OraCompRes::Pass) {
                OraCompRes::Pass
            } else {
                OraCompRes::Error
            },
        );
    }
}

impl Fkey {
    /// The text of the four forms.
    fn forms_text(&self, mutator: &mut Mutator, t: &IrTree, stmt: IrId) -> Option<[String; 4]> {
        let table = single_table(t, stmt)?;
        let predicate = t.to_string(where_expr(t, stmt)?);
        if names_system_column(&predicate) {
            return None;
        }
        let tables = tables_of(&mutator.ctx);
        let base = tables.iter().find(|x| x.name == table.name)?.clone();
        // The predicate can name any column of the table, so the parent
        // needs all of them, with their types.
        let column_count = mutator.ctx.m_tables.get(&table.name)?.len();
        if base.columns.len() != column_count
            || base
                .columns
                .iter()
                .any(|c| CHILD_COLUMN_NAMES.contains(&c.name.as_str()))
        {
            return None;
        }
        // The mutator learns table names from the queue, so a table of the
        // test case can name an FKEY table of an earlier test case, as in
        // `REFERENCES fk53p (c2)`. SQLite accepts the name before the
        // table exists, and then that FK also checks the real parent. A
        // random part makes the names of this test case new.
        let id = mutator.gen_id_name();
        let prefix = format!(
            "fk{}x{}",
            id.trim_start_matches('v'),
            mutator.rng.rand_int(10_000)
        );
        let mut generator = Generator {
            rng: &mut mutator.rng,
            ctx: &mutator.ctx,
            dialect: self.dialect,
        };
        let scenario = generator.scenario(prefix, &tables, &base, table.alias, predicate)?;
        Some(scenario.forms())
    }
}

/// True when the predicate names a system column of PostgreSQL or a name
/// of the rowid. The values of the system columns differ between the real
/// pair and the shadow pair: the FK check of a child row locks its parent
/// row, and the lock sets `xmax`. tursopg has no system columns, but a
/// predicate with one must not run on PostgreSQL either, because
/// PostgreSQL validates the model. For the same reason, FKEY does not use
/// `oid`, `rowid` and `_rowid_`: tursopg reads them as the rowid, and
/// PostgreSQL has no such column. Also, the copy into the real parent has
/// no ORDER BY, thus the two parents can give a row different rowids.
fn names_system_column(predicate: &str) -> bool {
    const SYSTEM_COLUMNS: &[&str] = &[
        "xmin", "xmax", "cmin", "cmax", "ctid", "tableoid", "oid", "rowid", "_rowid_",
    ];
    predicate
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .any(|word| SYSTEM_COLUMNS.contains(&word.to_ascii_lowercase().as_str()))
}

/// The names of the child columns: the key columns and the payload. They
/// are not names of the parent, so the predicate cannot name them.
const CHILD_COLUMN_NAMES: &[&str] = &["r0", "r1", "n0"];

/// An FK test: the tables, the FK and the test statement.
#[derive(Debug, Clone)]
struct Scenario {
    /// `fkN`: the start of the names of the tables and of the index.
    prefix: String,
    /// The table of the oracle SELECT.
    table: String,
    /// The alias of the oracle SELECT, when it has one.
    alias: Option<String>,
    /// The WHERE clause of the test statement: the predicate of the
    /// oracle SELECT, a key of an extra row, or the two joined with OR.
    predicate: String,
    /// The keys of the extra rows: one literal for each key column. The
    /// setup adds a parent row for each, and child rows for the first
    /// two. Many test cases have empty tables, and without these rows the
    /// test statement then changes no row.
    rows: Vec<Vec<String>>,
    /// A key that no extra row has: a new key for an UPDATE, and a child
    /// key without a parent.
    fresh: Vec<String>,
    /// The columns of the parent: all the columns of `table`, without
    /// their sequences (see `Generator::parent_columns`).
    columns: Vec<Column>,
    keys: Vec<Key>,
    /// The parent key is the PRIMARY KEY, or else a UNIQUE constraint.
    primary_key: bool,
    /// A key of one column only: the parent key is a column constraint.
    parent_column_constraint: bool,
    /// A key of one column only: the FK is a column constraint.
    child_column_constraint: bool,
    /// The FK names the parent columns. When it does not, it refers to
    /// the primary key.
    names_parent_columns: bool,
    /// A UNIQUE key only: the parent rows with a NULL key stay.
    null_parent_keys: bool,
    /// The table that gives the child rows.
    source: String,
    payload: Option<Payload>,
    on_delete: FkAction,
    on_update: FkAction,
    /// `ON ... NO ACTION` is written out. Else it is left to the default.
    explicit_no_action: bool,
    /// An index on the child key: turso then finds the child rows with an
    /// index search, else with a table scan.
    index: bool,
    /// PostgreSQL mode: the setup starts with `RESET ROLE`. A test case
    /// that runs `SET ROLE` with a role that cannot create tables in
    /// `public` gives no compared pair without it.
    reset_role: bool,
    /// SQLite mode: SQLite reads `x IS NOT TRUE` as a truth test, not as
    /// a comparison of two values. A `BOOLEAN` column of SQLite can hold
    /// 4, and `4 IS NOT TRUE` is false, but an UPDATE to TRUE changes the
    /// key 4 to 1. Thus the model writes a new key `TRUE` or `FALSE` as
    /// `1` or `0`.
    integer_truth_values: bool,
    test: Test,
}

/// A column of the FK: a key column of the parent and the child column
/// that refers to it.
#[derive(Debug, Clone)]
struct Key {
    /// The parent column: a column of the table of the oracle SELECT.
    parent: String,
    /// The child column: `r0` or `r1`.
    child: String,
    /// The type as the table writes it. Both columns get it, with its
    /// modifiers, so that both have the same SQLite affinity.
    type_name: String,
    key_type: KeyType,
    /// The column of the source table that fills the child column.
    source: String,
    /// The DEFAULT of the child column.
    default: Option<String>,
}

/// A child column that is not a key column.
#[derive(Debug, Clone)]
struct Payload {
    type_name: String,
    /// The column of the source table that fills it.
    source: String,
}

/// `column = value` in a SET clause.
#[derive(Debug, Clone)]
struct Assignment {
    column: String,
    value: String,
    /// The value does not read a column. The model then writes it as it
    /// is. Else the model reads it from the parent row with a subquery.
    constant: bool,
}

/// The statement that runs on the real pair and on the shadow pair.
#[derive(Debug, Clone)]
enum Test {
    /// `DELETE FROM p AS a WHERE p`.
    DeleteParent,
    /// `UPDATE p AS a SET ... WHERE p`.
    UpdateParent(Vec<Assignment>),
    /// `INSERT INTO p AS a (k, ...) VALUES (<row>) ON CONFLICT (k, ...) DO
    /// UPDATE SET ...`: an UPDATE of the parent row whose key is `row`, or
    /// an INSERT of a new parent row. turso compiles DO UPDATE with its own
    /// copy of the UPDATE code.
    UpsertParent {
        row: Vec<String>,
        sets: Vec<Assignment>,
    },
    /// `INSERT INTO c (r0, ...) SELECT <values> FROM t [AS a] WHERE p`.
    InsertChild(Vec<String>),
    /// `INSERT INTO c (r0, ...) VALUES (...), ...`: keys of extra rows,
    /// the fresh key and NULL.
    InsertRows(Vec<Vec<String>>),
    /// `UPDATE c AS x SET ... WHERE <filter>`.
    UpdateChild {
        sets: Vec<Assignment>,
        filter: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FkAction {
    NoAction,
    Restrict,
    Cascade,
    SetNull,
    SetDefault,
}

impl FkAction {
    fn sql(self) -> &'static str {
        match self {
            FkAction::NoAction => "NO ACTION",
            FkAction::Restrict => "RESTRICT",
            FkAction::Cascade => "CASCADE",
            FkAction::SetNull => "SET NULL",
            FkAction::SetDefault => "SET DEFAULT",
        }
    }
}

/// The types that a key can have. For a key, "equal" must mean "the
/// same stored value". `numeric` (`1.0 = 1.00`), floating point (`-0.0 =
/// 0.0`), `interval` (`1 day = 24 hours`), `jsonb`, `char(n)` and
/// `citext` do not obey this rule, so they are not key types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyType {
    Int2,
    Int4,
    Int8,
    Text,
    Varchar,
    Bool,
    Date,
    Time,
    Timestamp,
    Timestamptz,
    Uuid,
    Bytea,
}

/// The key type of a declared type (from `schema::base_type_name`).
fn key_type(declared_type: &str) -> Option<KeyType> {
    Some(match declared_type {
        "int2" | "smallint" => KeyType::Int2,
        "int" | "integer" | "int4" => KeyType::Int4,
        "int8" | "bigint" => KeyType::Int8,
        "text" => KeyType::Text,
        "varchar" | "character varying" => KeyType::Varchar,
        "bool" | "boolean" => KeyType::Bool,
        "date" => KeyType::Date,
        "time" | "time without time zone" => KeyType::Time,
        "timestamp" | "timestamp without time zone" => KeyType::Timestamp,
        "timestamptz" | "timestamp with time zone" => KeyType::Timestamptz,
        "uuid" => KeyType::Uuid,
        "bytea" => KeyType::Bytea,
        _ => return None,
    })
}

impl KeyType {
    fn is_integer(self) -> bool {
        matches!(self, KeyType::Int2 | KeyType::Int4 | KeyType::Int8)
    }

    /// True when tursopg fails every FK action (CASCADE, SET NULL, SET
    /// DEFAULT) on a key of this type: finding 25 in `docs/turso-bugs.md`.
    /// The action reads the stored value of the key as text
    /// (`invalid input syntax for type date: "7305"`). Without this rule,
    /// the finding is most of the reports of a campaign in PostgreSQL mode.
    fn actions_fail_on_postgres(self) -> bool {
        matches!(
            self,
            KeyType::Date | KeyType::Time | KeyType::Timestamp | KeyType::Timestamptz
        )
    }

    /// True when PostgreSQL has `max()` for the type (it has none for
    /// `boolean`, `uuid` and `bytea`).
    fn has_max(self) -> bool {
        !matches!(self, KeyType::Bool | KeyType::Uuid | KeyType::Bytea)
    }

    /// The value number `i` (0 to 3) of a fixed list of values of the
    /// type. The values are short, so they fit a `varchar(n)` column.
    fn fixed_literal(self, i: usize) -> String {
        let n = i + 1;
        match self {
            KeyType::Int2 | KeyType::Int4 | KeyType::Int8 => n.to_string(),
            KeyType::Text | KeyType::Varchar | KeyType::Bytea => {
                format!("'{}'", char::from(b'a' + i as u8))
            }
            KeyType::Bool => if i % 2 == 0 { "TRUE" } else { "FALSE" }.to_string(),
            KeyType::Date => format!("'2020-01-0{n}'"),
            KeyType::Time => format!("'10:0{n}:00'"),
            KeyType::Timestamp => format!("'2020-01-01 10:0{n}:00'"),
            KeyType::Timestamptz => format!("'2020-01-01 10:0{n}:00+00'"),
            KeyType::Uuid => format!("'00000000-0000-0000-0000-00000000000{n}'"),
        }
    }

    /// A literal of the test case that fits the type. The literals of the
    /// test case are often key values, so they find parent rows.
    /// `max_length` is the length limit of a `varchar(n)` column.
    fn literal(self, ctx: &FixContext, rng: &mut Rng, max_length: Option<usize>) -> Option<String> {
        match self {
            KeyType::Int2 | KeyType::Int4 | KeyType::Int8 => {
                let range = match self {
                    KeyType::Int2 => i64::from(i16::MIN)..=i64::from(i16::MAX),
                    KeyType::Int4 => i64::from(i32::MIN)..=i64::from(i32::MAX),
                    _ => i64::MIN..=i64::MAX,
                };
                let fits: Vec<i64> = ctx
                    .v_int_literals
                    .iter()
                    .copied()
                    .filter(|v| range.contains(v))
                    .collect();
                Some(
                    rng.choose(&fits)
                        .copied()
                        .unwrap_or_else(|| rng.rand_int(10) as i64)
                        .to_string(),
                )
            }
            KeyType::Bool => Some(if rng.chance(1, 2) { "TRUE" } else { "FALSE" }.to_string()),
            _ => {
                let fits: Vec<&String> = ctx
                    .v_string_literals
                    .iter()
                    .filter(|s| {
                        self.accepts(s) && max_length.is_none_or(|m| s.chars().count() <= m)
                    })
                    .collect();
                rng.choose(&fits).map(|s| format!("'{s}'"))
            }
        }
    }

    /// True when the text of a string literal is a value of the type. The
    /// printer of the parser does not escape quotes, so a text with a
    /// quote cannot be a literal.
    fn accepts(self, text: &str) -> bool {
        if text.contains('\'') || text.contains('\\') {
            return false;
        }
        match self {
            KeyType::Text | KeyType::Varchar | KeyType::Bytea => true,
            KeyType::Date => looks_like_date(text),
            KeyType::Time => looks_like_time(text),
            KeyType::Timestamp | KeyType::Timestamptz => {
                text.len() >= 10 && text.is_char_boundary(10) && looks_like_date(&text[..10])
            }
            KeyType::Uuid => looks_like_uuid(text),
            KeyType::Int2 | KeyType::Int4 | KeyType::Int8 | KeyType::Bool => false,
        }
    }
}

/// `YYYY-MM-DD`.
fn looks_like_date(text: &str) -> bool {
    let b = text.as_bytes();
    b.len() == 10
        && b.iter().enumerate().all(|(i, c)| match i {
            4 | 7 => *c == b'-',
            _ => c.is_ascii_digit(),
        })
}

/// `HH:MM` or `HH:MM:SS`.
fn looks_like_time(text: &str) -> bool {
    let b = text.as_bytes();
    (b.len() == 5 || b.len() == 8)
        && b.iter().enumerate().all(|(i, c)| match i {
            2 | 5 => *c == b':',
            _ => c.is_ascii_digit(),
        })
}

/// `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx` with hexadecimal digits.
fn looks_like_uuid(text: &str) -> bool {
    let b = text.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => *c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
}

/// Make a random scenario from the tables of the test case.
struct Generator<'a> {
    rng: &'a mut Rng,
    ctx: &'a FixContext,
    dialect: Dialect,
}

impl Generator<'_> {
    fn scenario(
        &mut self,
        prefix: String,
        tables: &[Table],
        base: &Table,
        alias: Option<String>,
        predicate: String,
    ) -> Option<Scenario> {
        let candidates: Vec<(Column, KeyType)> = base
            .columns
            .iter()
            .filter_map(|c| key_type(&c.declared_type).map(|k| (c.clone(), k)))
            .collect();
        if candidates.is_empty() {
            return None;
        }
        let key_count = if candidates.len() > 1 && self.rng.chance(1, 4) {
            2
        } else {
            1
        };
        let mut chosen = self.pick(&candidates, key_count);
        if chosen.len() == 2 && self.rng.chance(1, 2) {
            chosen.swap(0, 1);
        }
        let actions_work = self.dialect == Dialect::Sqlite
            || chosen.iter().all(|(_, k)| !k.actions_fail_on_postgres());
        let (source, source_columns, payload) = self.source(tables, base, &chosen);
        let mut keys = Vec::new();
        for (i, (column, key_type)) in chosen.iter().enumerate() {
            let default = if self.rng.chance(1, 2) {
                key_type.literal(self.ctx, self.rng, max_length(&column.type_name))
            } else {
                None
            };
            keys.push(Key {
                parent: column.name.clone(),
                child: CHILD_COLUMN_NAMES[i].to_string(),
                type_name: column.type_name.clone(),
                key_type: *key_type,
                source: source_columns[i].clone(),
                default,
            });
        }
        let primary_key = self.rng.chance(1, 2);
        let one_column = keys.len() == 1;
        let mut scenario = Scenario {
            prefix,
            table: base.name.clone(),
            alias,
            predicate,
            rows: Vec::new(),
            fresh: Vec::new(),
            columns: self.parent_columns(base),
            keys,
            primary_key,
            parent_column_constraint: one_column && self.rng.chance(1, 2),
            child_column_constraint: one_column && self.rng.chance(1, 2),
            names_parent_columns: !primary_key || self.rng.chance(3, 4),
            null_parent_keys: !primary_key && self.rng.chance(1, 2),
            source,
            payload,
            on_delete: self.action(actions_work),
            on_update: self.action(actions_work),
            explicit_no_action: self.rng.chance(1, 2),
            index: self.rng.chance(1, 2),
            reset_role: self.dialect == Dialect::Postgres,
            integer_truth_values: self.dialect == Dialect::Sqlite,
            test: Test::DeleteParent,
        };
        (scenario.rows, scenario.fresh) = self.extra_rows(&scenario.keys);
        scenario.predicate = self.test_predicate(&scenario);
        scenario.test = self.test(&scenario);
        Some(scenario)
    }

    /// The columns of the parent tables. In PostgreSQL, a `serial` column
    /// gets its DEFAULT from a sequence of its own table. The setup adds
    /// the extra rows to the shadow parent only, so the two sequences
    /// differ, and an UPSERT that adds a row gets two different values.
    /// Thus a `serial` column becomes the integer type of the same size.
    fn parent_columns(&self, base: &Table) -> Vec<Column> {
        let mut columns = base.columns.clone();
        if self.dialect == Dialect::Postgres {
            for column in &mut columns {
                let integer = match column.declared_type.as_str() {
                    "smallserial" | "serial2" => "smallint",
                    "serial" | "serial4" => "int",
                    "bigserial" | "serial8" => "bigint",
                    _ => continue,
                };
                column.type_name = integer.to_string();
                column.declared_type = integer.to_string();
            }
        }
        columns
    }

    /// The keys of the extra rows, and the fresh key. One scenario in four
    /// gets no extra rows, so some tests see only the rows of the test
    /// case.
    fn extra_rows(&mut self, keys: &[Key]) -> (Vec<Vec<String>>, Vec<String>) {
        let fresh: Vec<String> = keys.iter().map(|k| k.key_type.fixed_literal(3)).collect();
        let mut rows: Vec<Vec<String>> = Vec::new();
        if self.rng.chance(1, 4) {
            return (rows, fresh);
        }
        for i in 0..3 {
            let mut row = Vec::new();
            for key in keys {
                let literal = if self.rng.chance(1, 4) {
                    key.literal(self.ctx, self.rng)
                } else {
                    None
                };
                row.push(literal.unwrap_or_else(|| key.key_type.fixed_literal(i)));
            }
            if row != fresh && !rows.contains(&row) {
                rows.push(row);
            }
        }
        (rows, fresh)
    }

    /// The WHERE clause of the test statement. With extra rows, half of
    /// the scenarios also select an extra row by its key. The predicate of
    /// the oracle SELECT seldom selects an extra row, because the other
    /// columns of an extra row are NULL.
    fn test_predicate(&mut self, s: &Scenario) -> String {
        let Some(row) = self.rng.choose(&s.rows) else {
            return s.predicate.clone();
        };
        let key = format!("{}.{} = {}", s.reference(), s.keys[0].parent, row[0]);
        match self.rng.rand_int(4) {
            0 => format!("({}) OR {key}", s.predicate),
            1 => key,
            _ => s.predicate.clone(),
        }
    }

    /// An FK action. Without `actions_work`, only the actions that check.
    fn action(&mut self, actions_work: bool) -> FkAction {
        let all = [
            FkAction::NoAction,
            FkAction::Restrict,
            FkAction::Cascade,
            FkAction::SetNull,
            FkAction::SetDefault,
        ];
        let count = if actions_work { all.len() } else { 2 };
        all[self.rng.rand_int(count)]
    }

    /// The table that gives the child rows, its column for each key
    /// column, and the payload. The table of the oracle SELECT gives
    /// children to each parent key. Another table gives children to the
    /// key values that it shares with the parent.
    fn source(
        &mut self,
        tables: &[Table],
        base: &Table,
        keys: &[(Column, KeyType)],
    ) -> (String, Vec<String>, Option<Payload>) {
        let mut options: Vec<(&Table, Vec<String>)> = Vec::new();
        if self.rng.chance(1, 2) {
            for table in tables {
                if let Some(columns) = self.columns_for(table, keys) {
                    options.push((table, columns));
                }
            }
        }
        let (table, columns) = match self.rng.choose(&options) {
            Some((table, columns)) => (*table, columns.clone()),
            None => (base, keys.iter().map(|(c, _)| c.name.clone()).collect()),
        };
        let payloads: Vec<&Column> = table
            .columns
            .iter()
            .filter(|c| !columns.contains(&c.name) && !c.declared_type.contains("serial"))
            .collect();
        let payload = if self.rng.chance(9, 10) {
            self.rng.choose(&payloads).map(|c| Payload {
                type_name: c.type_name.clone(),
                source: c.name.clone(),
            })
        } else {
            None
        };
        (table.name.clone(), columns, payload)
    }

    /// A different column of the table for each key column, of the same
    /// key type.
    fn columns_for(&mut self, table: &Table, keys: &[(Column, KeyType)]) -> Option<Vec<String>> {
        let mut used: Vec<String> = Vec::new();
        for (_, key) in keys {
            let choices: Vec<&Column> = table
                .columns
                .iter()
                .filter(|c| key_type(&c.declared_type) == Some(*key) && !used.contains(&c.name))
                .collect();
            let column = self.rng.choose(&choices)?;
            used.push(column.name.clone());
        }
        Some(used)
    }

    fn test(&mut self, s: &Scenario) -> Test {
        match self.rng.rand_int(20) {
            0..=4 => Test::DeleteParent,
            5..=10 => Test::UpdateParent(self.parent_assignments(s)),
            11..=13 => Test::UpsertParent {
                row: self.upsert_row(s),
                sets: self.parent_assignments(s),
            },
            14..=16 if !s.rows.is_empty() && self.rng.chance(1, 2) => {
                Test::InsertRows(self.insert_rows(s))
            }
            14..=16 => Test::InsertChild(self.child_values(s)),
            _ => self.update_child(s),
        }
    }

    /// The key of the VALUES row of an UPSERT on the parent: the key of an
    /// extra row, which conflicts with a parent row, or the fresh key or
    /// a literal, which usually makes a new parent row. It is never NULL,
    /// because a NULL key does not conflict, and a PRIMARY KEY refuses it.
    fn upsert_row(&mut self, s: &Scenario) -> Vec<String> {
        if !s.rows.is_empty() && self.rng.chance(2, 3) {
            return self
                .rng
                .choose(&s.rows)
                .cloned()
                .expect("the scenario has extra rows");
        }
        s.keys
            .iter()
            .zip(&s.fresh)
            .map(|(key, fresh)| {
                if self.rng.chance(1, 2) {
                    key.literal(self.ctx, self.rng)
                        .unwrap_or_else(|| fresh.clone())
                } else {
                    fresh.clone()
                }
            })
            .collect()
    }

    /// The rows of an INSERT into the child with VALUES: one to three
    /// keys of extra rows, the fresh key or a NULL key.
    fn insert_rows(&mut self, s: &Scenario) -> Vec<Vec<String>> {
        let mut options = s.rows.clone();
        options.push(s.fresh.clone());
        options.push(s.keys.iter().map(|_| "NULL".to_string()).collect());
        let count = 1 + self.rng.rand_int(3);
        (0..count)
            .map(|_| {
                self.rng
                    .choose(&options)
                    .cloned()
                    .expect("the fresh key is always an option")
            })
            .collect()
    }

    /// The SET clause of an UPDATE of the parent. It sets one or more key
    /// columns, and sometimes a column that is not a key. A SET clause
    /// without a key column must not start the FK code.
    fn parent_assignments(&mut self, s: &Scenario) -> Vec<Assignment> {
        let reference = s.reference().to_string();
        let mut sets = Vec::new();
        for key in &s.keys {
            let chance = if s.keys.len() == 1 { 9 } else { 6 };
            if self.rng.chance(chance, 10) {
                let (value, constant) = self.new_key(s, key, &reference);
                sets.push(Assignment {
                    column: key.parent.clone(),
                    value,
                    constant,
                });
            }
        }
        if sets.is_empty() || self.rng.chance(1, 5) {
            let others: Vec<&Column> = s
                .columns
                .iter()
                .filter(|c| !s.keys.iter().any(|k| k.parent == c.name))
                .collect();
            if let Some(column) = self.rng.choose(&others) {
                let value = if self.rng.chance(1, 2) {
                    "NULL".to_string()
                } else {
                    format!("{reference}.{}", column.name)
                };
                sets.push(Assignment {
                    column: column.name.clone(),
                    constant: value == "NULL",
                    value,
                });
            }
        }
        if sets.is_empty() {
            let key = &s.keys[0];
            sets.push(Assignment {
                column: key.parent.clone(),
                value: format!("{reference}.{}", key.parent),
                constant: false,
            });
        }
        sets
    }

    /// The new value of a parent key column: another column of the same
    /// type, the key itself, the key plus or minus one, NULL (a UNIQUE key
    /// only), the fresh key, the key of an extra row or a literal. The
    /// second value is true for a constant.
    fn new_key(&mut self, s: &Scenario, key: &Key, reference: &str) -> (String, bool) {
        let mut options: Vec<(String, bool)> = s
            .columns
            .iter()
            .filter(|c| c.name != key.parent && key_type(&c.declared_type) == Some(key.key_type))
            .map(|c| (format!("{reference}.{}", c.name), false))
            .collect();
        options.push((format!("{reference}.{}", key.parent), false));
        if key.key_type.is_integer() {
            options.push((format!("{reference}.{} + 1", key.parent), false));
            options.push((format!("{reference}.{} - 1", key.parent), false));
        }
        if !s.primary_key {
            options.push(("NULL".to_string(), true));
        }
        for _ in 0..2 {
            if let Some(literal) = key.literal(self.ctx, self.rng) {
                options.push((literal, true));
            }
        }
        // The fresh key twice: a key that moves to a new value starts the
        // ON UPDATE action, and two rows that move to it fail the UNIQUE
        // check.
        let column = s
            .keys
            .iter()
            .position(|k| k.parent == key.parent)
            .expect("the key is a key of the scenario");
        options.push((s.fresh[column].clone(), true));
        options.push((s.fresh[column].clone(), true));
        if let Some(row) = self.rng.choose(&s.rows) {
            options.push((row[column].clone(), true));
        }
        self.rng
            .choose(&options)
            .cloned()
            .expect("the key itself is always an option")
    }

    /// The values of an INSERT into the child: a column of the table of
    /// the oracle SELECT, NULL or a literal, for each key column. Some of
    /// them are not parent keys.
    fn child_values(&mut self, s: &Scenario) -> Vec<String> {
        let reference = s.reference().to_string();
        let mut values = Vec::new();
        for key in &s.keys {
            let columns: Vec<String> = s
                .columns
                .iter()
                .filter(|c| key_type(&c.declared_type) == Some(key.key_type))
                .map(|c| format!("{reference}.{}", c.name))
                .collect();
            let value = match self.rng.rand_int(8) {
                0 => Some("NULL".to_string()),
                1 | 2 => key.literal(self.ctx, self.rng),
                _ => None,
            };
            values.push(value.unwrap_or_else(|| {
                self.rng
                    .choose(&columns)
                    .cloned()
                    .expect("the key column has the key type")
            }));
        }
        values
    }

    /// An UPDATE of the child key. The filter is sometimes the predicate:
    /// the child rows whose parent the predicate selects.
    fn update_child(&mut self, s: &Scenario) -> Test {
        let alias = s.child_alias();
        let mut sets = Vec::new();
        for (column, key) in s.keys.iter().enumerate() {
            if s.keys.len() > 1 && self.rng.chance(1, 3) {
                continue;
            }
            let value = match self.rng.rand_int(8) {
                0 => Some("NULL".to_string()),
                1 | 2 => key.literal(self.ctx, self.rng),
                4 => Some(s.fresh[column].clone()),
                5 => self.rng.choose(&s.rows).map(|row| row[column].clone()),
                3 if key.key_type.has_max() => Some(format!(
                    "(SELECT max({}.{}) FROM {} WHERE {})",
                    s.reference(),
                    key.parent,
                    s.table_with_alias(),
                    s.predicate
                )),
                _ => None,
            };
            sets.push(Assignment {
                column: key.child.clone(),
                value: value.unwrap_or_else(|| format!("{alias}.{}", key.child)),
                constant: false,
            });
        }
        if sets.is_empty() {
            let key = &s.keys[0];
            sets.push(Assignment {
                column: key.child.clone(),
                value: "NULL".to_string(),
                constant: true,
            });
        }
        if s.payload.is_some() && self.rng.chance(1, 4) {
            sets.push(Assignment {
                column: CHILD_COLUMN_NAMES[2].to_string(),
                value: "NULL".to_string(),
                constant: true,
            });
        }
        let first = &s.keys[0].child;
        let filter = match self.rng.rand_int(5) {
            0 => "TRUE".to_string(),
            1 => format!("{alias}.{first} IS NOT NULL"),
            2 => format!("{alias}.{first} IS NULL"),
            _ => {
                let equal: Vec<String> = s
                    .keys
                    .iter()
                    .map(|k| format!("{}.{} = {alias}.{}", s.reference(), k.parent, k.child))
                    .collect();
                format!(
                    "EXISTS (SELECT 1 FROM {} WHERE ({}) AND {})",
                    s.table_with_alias(),
                    s.predicate,
                    equal.join(" AND ")
                )
            }
        };
        Test::UpdateChild { sets, filter }
    }

    /// `count` random distinct items, in the order of `items`.
    fn pick<T: Clone>(&mut self, items: &[T], count: usize) -> Vec<T> {
        let mut indexes: Vec<usize> = (0..items.len()).collect();
        for i in (1..indexes.len()).rev() {
            let j = self.rng.rand_int(i + 1);
            indexes.swap(i, j);
        }
        indexes.truncate(count.min(items.len()));
        indexes.sort_unstable();
        indexes.into_iter().map(|i| items[i].clone()).collect()
    }
}

impl Key {
    /// A literal of the test case that fits the type of the key, with its
    /// length limit.
    fn literal(&self, ctx: &FixContext, rng: &mut Rng) -> Option<String> {
        self.key_type.literal(ctx, rng, max_length(&self.type_name))
    }
}

/// The length limit of a `varchar(n)` type: a longer literal fails on
/// PostgreSQL.
fn max_length(type_name: &str) -> Option<usize> {
    let lower = type_name.to_ascii_lowercase();
    if !lower.starts_with("varchar") && !lower.starts_with("character varying") {
        return None;
    }
    let open = lower.find('(')?;
    let close = open + lower[open..].find(')')?;
    lower[open + 1..close].trim().parse().ok()
}

/// The pair with the FK, or the pair without it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Real,
    Shadow,
}

impl Scenario {
    fn forms(&self) -> [String; 4] {
        [
            self.setup(),
            self.model(),
            self.test_statement(Side::Real),
            self.state(Side::Real).join("; "),
        ]
    }

    fn parent(&self, side: Side) -> String {
        match side {
            Side::Real => format!("{}p", self.prefix),
            Side::Shadow => format!("{}ps", self.prefix),
        }
    }

    fn child(&self, side: Side) -> String {
        match side {
            Side::Real => format!("{}c", self.prefix),
            Side::Shadow => format!("{}cs", self.prefix),
        }
    }

    /// The alias of the child in an UPDATE of the child. It is the same
    /// on both sides, so the two statements differ only in the table name.
    fn child_alias(&self) -> String {
        format!("{}a", self.prefix)
    }

    /// The name with which the predicate reads the columns: the alias of
    /// the oracle SELECT, or its table.
    fn reference(&self) -> &str {
        self.alias.as_deref().unwrap_or(&self.table)
    }

    /// The FROM clause of the oracle SELECT.
    fn table_with_alias(&self) -> String {
        match &self.alias {
            Some(alias) => format!("{} AS {alias}", self.table),
            None => self.table.clone(),
        }
    }

    fn parent_key_list(&self) -> String {
        let names: Vec<&str> = self.keys.iter().map(|k| k.parent.as_str()).collect();
        names.join(", ")
    }

    fn child_key_list(&self) -> String {
        let names: Vec<&str> = self.keys.iter().map(|k| k.child.as_str()).collect();
        names.join(", ")
    }

    /// Form 0: make the pairs, fill the shadow pair from the tables of
    /// the test case, copy it into the real pair, and select the real rows.
    /// The shadow pair is filled first, so a real INSERT that fails leaves
    /// fewer rows in the real pair than in the shadow pair. The `setup`
    /// row shows the difference.
    fn setup(&self) -> String {
        let mut statements = Vec::new();
        if self.reset_role {
            statements.push("RESET ROLE".to_string());
        }
        statements.push(self.create_parent(Side::Real));
        statements.push(self.create_child(Side::Real));
        if self.index {
            statements.push(format!(
                "CREATE INDEX {}i ON {} ({})",
                self.prefix,
                self.child(Side::Real),
                self.child_key_list()
            ));
        }
        statements.push(self.create_parent(Side::Shadow));
        statements.push(self.create_child(Side::Shadow));
        statements.push(self.fill_parent());
        statements.extend(self.extra_parents());
        statements.push(self.fill_child());
        statements.extend(self.extra_children());
        let tables = [
            self.parent(Side::Real),
            self.parent(Side::Shadow),
            self.child(Side::Real),
            self.child(Side::Shadow),
        ];
        statements.push(format!(
            "INSERT INTO {} SELECT * FROM {}",
            tables[0], tables[1]
        ));
        statements.push(format!(
            "INSERT INTO {} SELECT * FROM {}",
            tables[2], tables[3]
        ));
        let counts: Vec<String> = tables
            .iter()
            .map(|t| format!("(SELECT count(*) FROM {t})"))
            .collect();
        statements.push(format!("SELECT 'setup', {}", counts.join(", ")));
        statements.extend(self.state(Side::Real));
        statements.join("; ")
    }

    fn create_parent(&self, side: Side) -> String {
        let constraint = if self.primary_key {
            "PRIMARY KEY"
        } else {
            "UNIQUE"
        };
        let mut definitions: Vec<String> = self
            .columns
            .iter()
            .map(|c| {
                if self.parent_column_constraint && c.name == self.keys[0].parent {
                    format!("{} {} {constraint}", c.name, c.type_name)
                } else {
                    format!("{} {}", c.name, c.type_name)
                }
            })
            .collect();
        if !self.parent_column_constraint {
            definitions.push(format!("{constraint} ({})", self.parent_key_list()));
        }
        format!(
            "CREATE TABLE {} ({})",
            self.parent(side),
            definitions.join(", ")
        )
    }

    /// The child table. Only the real child has the FK.
    fn create_child(&self, side: Side) -> String {
        let real = side == Side::Real;
        let mut definitions = Vec::new();
        for key in &self.keys {
            let mut definition = format!("{} {}", key.child, key.type_name);
            if let Some(default) = &key.default {
                definition.push_str(&format!(" DEFAULT {default}"));
            }
            if real && self.child_column_constraint {
                definition.push_str(&format!(" REFERENCES {}", self.referenced()));
            }
            definitions.push(definition);
        }
        if let Some(payload) = &self.payload {
            definitions.push(format!("{} {}", CHILD_COLUMN_NAMES[2], payload.type_name));
        }
        if real && !self.child_column_constraint {
            definitions.push(format!(
                "FOREIGN KEY ({}) REFERENCES {}",
                self.child_key_list(),
                self.referenced()
            ));
        }
        format!(
            "CREATE TABLE {} ({})",
            self.child(side),
            definitions.join(", ")
        )
    }

    /// The text after `REFERENCES`: the parent, its key columns and the
    /// actions.
    fn referenced(&self) -> String {
        let mut text = self.parent(Side::Real);
        if self.names_parent_columns {
            text.push_str(&format!(" ({})", self.parent_key_list()));
        }
        for (event, action) in [("DELETE", self.on_delete), ("UPDATE", self.on_update)] {
            if action != FkAction::NoAction || self.explicit_no_action {
                text.push_str(&format!(" ON {event} {}", action.sql()));
            }
        }
        text
    }

    /// One shadow parent row for each key value of the table of the
    /// oracle SELECT: `ON CONFLICT DO NOTHING` drops the rows with a key
    /// that an earlier row has.
    fn fill_parent(&self) -> String {
        let t = &self.table;
        let columns: Vec<String> = self
            .columns
            .iter()
            .map(|c| format!("{t}.{}", c.name))
            .collect();
        let filter = if self.null_parent_keys {
            "TRUE".to_string()
        } else {
            let not_null: Vec<String> = self
                .keys
                .iter()
                .map(|k| format!("{t}.{} IS NOT NULL", k.parent))
                .collect();
            not_null.join(" AND ")
        };
        format!(
            "INSERT INTO {} SELECT {} FROM {t} WHERE {filter} LIMIT {MAX_ROWS} ON CONFLICT DO NOTHING",
            self.parent(Side::Shadow),
            columns.join(", ")
        )
    }

    /// A shadow parent row for each extra key. `ON CONFLICT DO NOTHING`
    /// drops an extra key that a row of the test case has.
    fn extra_parents(&self) -> Option<String> {
        if self.rows.is_empty() {
            return None;
        }
        Some(format!(
            "INSERT INTO {} ({}) VALUES {} ON CONFLICT DO NOTHING",
            self.parent(Side::Shadow),
            self.parent_key_list(),
            values(&self.rows.iter().collect::<Vec<_>>())
        ))
    }

    /// The extra shadow child rows: two children of the first extra row,
    /// one of the second, and one with a NULL in its last key column.
    fn extra_children(&self) -> Option<String> {
        let first = self.rows.first()?;
        let mut null_key = first.clone();
        *null_key.last_mut().expect("a key has a column") = "NULL".to_string();
        let mut rows = vec![first, first];
        rows.extend(self.rows.get(1));
        rows.push(&null_key);
        Some(format!(
            "INSERT INTO {} ({}) VALUES {}",
            self.child(Side::Shadow),
            self.child_key_list(),
            values(&rows)
        ))
    }

    /// The shadow child rows: the rows of the source table whose key is a
    /// parent key or has a NULL (MATCH SIMPLE). Thus the start state obeys
    /// the FK.
    fn fill_child(&self) -> String {
        let s = &self.source;
        let ps = self.parent(Side::Shadow);
        let mut columns: Vec<String> = self
            .keys
            .iter()
            .map(|k| format!("{s}.{}", k.source))
            .collect();
        if let Some(payload) = &self.payload {
            columns.push(format!("{s}.{}", payload.source));
        }
        let mut valid: Vec<String> = self
            .keys
            .iter()
            .map(|k| format!("{s}.{} IS NULL", k.source))
            .collect();
        let equal: Vec<String> = self
            .keys
            .iter()
            .map(|k| format!("{ps}.{} = {s}.{}", k.parent, k.source))
            .collect();
        valid.push(format!(
            "EXISTS (SELECT 1 FROM {ps} WHERE {})",
            equal.join(" AND ")
        ));
        format!(
            "INSERT INTO {} SELECT {} FROM {s} WHERE {} LIMIT {MAX_ROWS}",
            self.child(Side::Shadow),
            columns.join(", "),
            valid.join(" OR ")
        )
    }

    /// The rows of the parent and of the child. Each row starts with a
    /// tag, and has `c IS NULL` for each column, because the harness
    /// leaves out NULL values.
    fn state(&self, side: Side) -> [String; 2] {
        let parent: Vec<&str> = self.columns.iter().map(|c| c.name.as_str()).collect();
        let mut child: Vec<&str> = self.keys.iter().map(|k| k.child.as_str()).collect();
        if self.payload.is_some() {
            child.push(CHILD_COLUMN_NAMES[2]);
        }
        [
            state_select("p", &self.parent(side), &parent),
            state_select("c", &self.child(side), &child),
        ]
    }

    /// Form 1: the model on the shadow pair. The counts come first, then
    /// the action on the shadow child, then the test statement.
    fn model(&self) -> String {
        let mut statements = Vec::new();
        match &self.test {
            Test::DeleteParent => {
                let rows = self.children_of_changed_parents(None);
                if self.on_delete == FkAction::Restrict {
                    statements.push(self.restrict_count(&rows));
                }
                statements.extend(self.action_statement(self.on_delete, &rows, None));
            }
            Test::UpdateParent(sets) | Test::UpsertParent { sets, .. } => {
                if let Some(changed) = self.changed(sets) {
                    let rows = self.children_of_changed_parents(Some(&changed));
                    if self.on_update == FkAction::Restrict {
                        statements.push(self.restrict_count(&rows));
                    }
                    statements.push(self.ambiguous_count(&changed, sets));
                    statements.extend(self.action_statement(self.on_update, &rows, Some(sets)));
                }
            }
            Test::InsertChild(_) | Test::InsertRows(_) | Test::UpdateChild { .. } => {}
        }
        statements.push(self.test_statement(Side::Shadow));
        statements.push(self.orphan_count());
        statements.extend(self.state(Side::Shadow));
        statements.join("; ")
    }

    /// `a.k IS DISTINCT FROM (e)` for each key column that the UPDATE
    /// sets, joined with OR: the parent rows whose key changes. `None`
    /// when the UPDATE sets no key column. See `integer_truth_values` for
    /// `e` in SQLite mode.
    fn changed(&self, sets: &[Assignment]) -> Option<String> {
        let r = self.reference();
        let terms: Vec<String> = self
            .keys
            .iter()
            .filter_map(|k| {
                let set = sets.iter().find(|a| a.column == k.parent)?;
                let value = if self.integer_truth_values {
                    integer_truth_value(&set.value)
                } else {
                    &set.value
                };
                Some(format!("{r}.{} IS DISTINCT FROM ({value})", k.parent))
            })
            .collect();
        if terms.is_empty() {
            None
        } else {
            Some(terms.join(" OR "))
        }
    }

    /// The condition on a parent row that the test statement changes: the
    /// predicate, or the key of the VALUES row of an UPSERT.
    fn parent_filter(&self) -> String {
        let Test::UpsertParent { row, .. } = &self.test else {
            return self.predicate.clone();
        };
        let r = self.reference();
        let terms: Vec<String> = self
            .keys
            .iter()
            .zip(row)
            .map(|(k, value)| format!("{r}.{} = {value}", k.parent))
            .collect();
        terms.join(" AND ")
    }

    /// The condition on a shadow child row: its parent is a row that the
    /// test statement changes, and the key of that row changes.
    fn children_of_changed_parents(&self, changed: Option<&str>) -> String {
        let r = self.reference();
        let cs = self.child(Side::Shadow);
        let mut conditions = vec![format!("({})", self.parent_filter())];
        if let Some(changed) = changed {
            conditions.push(format!("({changed})"));
        }
        for k in &self.keys {
            conditions.push(format!("{r}.{} = {cs}.{}", k.parent, k.child));
        }
        format!(
            "EXISTS (SELECT 1 FROM {} AS {r} WHERE {})",
            self.parent(Side::Shadow),
            conditions.join(" AND ")
        )
    }

    /// The RESTRICT count: the child rows of the changed parents, before
    /// a row changes. RESTRICT fails when it is more than zero, also when
    /// the statement makes the old key again.
    fn restrict_count(&self, rows: &str) -> String {
        format!(
            "SELECT 'model:restrict', count(*) FROM {} WHERE {rows}",
            self.child(Side::Shadow)
        )
    }

    /// The parent rows whose new key is the old key of a changed row. The
    /// UNIQUE check then depends on the order in which the rows change,
    /// and a CASCADE can move a child twice. The verdict is then Error.
    fn ambiguous_count(&self, changed: &str, sets: &[Assignment]) -> String {
        let r = self.reference();
        let ps = self.parent(Side::Shadow);
        let old = format!("{}o", self.prefix);
        let old_keys: Vec<String> = self
            .keys
            .iter()
            .enumerate()
            .map(|(i, k)| format!("{r}.{} AS o{i}", k.parent))
            .collect();
        let equal: Vec<String> = self
            .new_keys(sets)
            .iter()
            .enumerate()
            .map(|(i, value)| format!("{old}.o{i} = ({value})"))
            .collect();
        let selected = format!("({}) AND ({changed})", self.parent_filter());
        format!(
            "SELECT 'model:ambiguous', count(*) FROM {ps} AS {r} WHERE {selected} AND EXISTS \
             (SELECT 1 FROM (SELECT {} FROM {ps} AS {r} WHERE {selected}) AS {old} WHERE {})",
            old_keys.join(", "),
            equal.join(" AND ")
        )
    }

    /// The new key of a parent row after the UPDATE: the value that the
    /// UPDATE sets, or the old value, for each key column.
    fn new_keys(&self, sets: &[Assignment]) -> Vec<String> {
        let r = self.reference();
        self.keys
            .iter()
            .map(|k| match sets.iter().find(|a| a.column == k.parent) {
                Some(set) => set.value.clone(),
                None => format!("{r}.{}", k.parent),
            })
            .collect()
    }

    /// The statement that does the work of the FK action on the shadow
    /// child. `sets` is the SET clause of an UPDATE test statement, and
    /// `None` for a DELETE.
    fn action_statement(
        &self,
        action: FkAction,
        rows: &str,
        sets: Option<&[Assignment]>,
    ) -> Option<String> {
        let cs = self.child(Side::Shadow);
        let values: Vec<String> = match action {
            FkAction::NoAction | FkAction::Restrict => return None,
            FkAction::Cascade => match sets {
                None => return Some(format!("DELETE FROM {cs} WHERE {rows}")),
                Some(sets) => self.cascaded_keys(sets),
            },
            FkAction::SetNull => self
                .keys
                .iter()
                .map(|k| format!("{} = NULL", k.child))
                .collect(),
            FkAction::SetDefault => self
                .keys
                .iter()
                .map(|k| format!("{} = {}", k.child, k.default.as_deref().unwrap_or("NULL")))
                .collect(),
        };
        if values.is_empty() {
            return None;
        }
        Some(format!(
            "UPDATE {cs} SET {} WHERE {rows}",
            values.join(", ")
        ))
    }

    /// `r = <the new key of the parent row>` for each key column that the
    /// UPDATE sets. A constant is written as it is. In PostgreSQL, a
    /// subquery would give the type `text` to a string literal, and
    /// `text` does not go into a `date` column.
    fn cascaded_keys(&self, sets: &[Assignment]) -> Vec<String> {
        let r = self.reference();
        let ps = self.parent(Side::Shadow);
        let cs = self.child(Side::Shadow);
        let parent_row: Vec<String> = self
            .keys
            .iter()
            .map(|k| format!("{r}.{} = {cs}.{}", k.parent, k.child))
            .collect();
        self.keys
            .iter()
            .filter_map(|k| {
                let set = sets.iter().find(|a| a.column == k.parent)?;
                Some(if set.constant {
                    format!("{} = {}", k.child, set.value)
                } else {
                    format!(
                        "{} = (SELECT {} FROM {ps} AS {r} WHERE {})",
                        k.child,
                        set.value,
                        parent_row.join(" AND ")
                    )
                })
            })
            .collect()
    }

    /// The orphan count after the test statement: the child rows without
    /// a NULL key column whose key is not a parent key. The real statement
    /// must fail when it is more than zero.
    fn orphan_count(&self) -> String {
        let ps = self.parent(Side::Shadow);
        let cs = self.child(Side::Shadow);
        let not_null: Vec<String> = self
            .keys
            .iter()
            .map(|k| format!("{cs}.{} IS NOT NULL", k.child))
            .collect();
        let equal: Vec<String> = self
            .keys
            .iter()
            .map(|k| format!("{ps}.{} = {cs}.{}", k.parent, k.child))
            .collect();
        format!(
            "SELECT 'model:orphans', count(*) FROM {cs} WHERE {} AND NOT EXISTS (SELECT 1 FROM {ps} WHERE {})",
            not_null.join(" AND "),
            equal.join(" AND ")
        )
    }

    /// The test statement on one side. The two texts differ only in the
    /// table names.
    fn test_statement(&self, side: Side) -> String {
        let r = self.reference();
        match &self.test {
            Test::DeleteParent => format!(
                "DELETE FROM {} AS {r} WHERE {}",
                self.parent(side),
                self.predicate
            ),
            Test::UpdateParent(sets) => format!(
                "UPDATE {} AS {r} SET {} WHERE {}",
                self.parent(side),
                assignments(sets),
                self.predicate
            ),
            Test::UpsertParent { row, sets } => format!(
                "INSERT INTO {} AS {r} ({keys}) VALUES ({}) ON CONFLICT ({keys}) DO UPDATE SET {}",
                self.parent(side),
                row.join(", "),
                assignments(sets),
                keys = self.parent_key_list()
            ),
            Test::InsertChild(values) => format!(
                "INSERT INTO {} ({}) SELECT {} FROM {} WHERE {}",
                self.child(side),
                self.child_key_list(),
                values.join(", "),
                self.table_with_alias(),
                self.predicate
            ),
            Test::InsertRows(rows) => format!(
                "INSERT INTO {} ({}) VALUES {}",
                self.child(side),
                self.child_key_list(),
                values(&rows.iter().collect::<Vec<_>>())
            ),
            Test::UpdateChild { sets, filter } => format!(
                "UPDATE {} AS {} SET {} WHERE {filter}",
                self.child(side),
                self.child_alias(),
                assignments(sets)
            ),
        }
    }
}

/// `SELECT '<tag>', c1, c2, c1 IS NULL, c2 IS NULL FROM <table>`.
fn state_select(tag: &str, table: &str, columns: &[&str]) -> String {
    let flags: Vec<String> = columns.iter().map(|c| format!("{c} IS NULL")).collect();
    format!(
        "SELECT '{tag}', {}, {} FROM {table}",
        columns.join(", "),
        flags.join(", ")
    )
}

fn assignments(sets: &[Assignment]) -> String {
    let parts: Vec<String> = sets
        .iter()
        .map(|a| format!("{} = {}", a.column, a.value))
        .collect();
    parts.join(", ")
}

/// `(a, b), (c, d)`: the rows of a VALUES clause.
fn values(rows: &[&Vec<String>]) -> String {
    let parts: Vec<String> = rows
        .iter()
        .map(|row| format!("({})", row.join(", ")))
        .collect();
    parts.join(", ")
}

/// The value of the keyword `TRUE` or `FALSE` in SQLite: `1` or `0`.
/// Other key values stay as they are.
fn integer_truth_value(value: &str) -> &str {
    if value.eq_ignore_ascii_case("TRUE") {
        "1"
    } else if value.eq_ignore_ascii_case("FALSE") {
        "0"
    } else {
        value
    }
}

// -- verdict ---------------------------------------------------------------------

/// The lines of each block of the output, without the markers: for each
/// form number, one block for each oracle SELECT, in order.
fn raw_blocks(output: &str) -> [Vec<Vec<String>>; FORM_COUNT] {
    let mut blocks: [Vec<Vec<String>>; FORM_COUNT] = Default::default();
    let mut open: Option<usize> = None;
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(n) = trimmed.strip_prefix("BEGIN VERI ") {
            open = n.parse::<usize>().ok().filter(|n| *n < FORM_COUNT);
            if let Some(n) = open {
                blocks[n].push(Vec::new());
            }
        } else if trimmed.starts_with("END VERI ") {
            open = None;
        } else if let Some(n) = open {
            if let Some(block) = blocks[n].last_mut() {
                block.push(line.trim_end().to_string());
            }
        }
    }
    blocks
}

/// The verdict for the four blocks of one oracle SELECT, and a note that
/// says why. The rules are in `docs/fk-oracle.md`.
fn judge(blocks: [&[String]; FORM_COUNT]) -> (OraCompRes, &'static str) {
    let [setup, model, test, after] = blocks;
    // The lines of block 0 that must hold no error.
    let mut checked_setup = setup;
    if let Some((row, counts)) = setup_counts(setup) {
        if counts[0] != counts[1] || counts[2] != counts[3] {
            // When an INSERT into the shadow parent fails, for example on a
            // domain whose default fails its own CHECK, the shadow child
            // can get rows without a parent. Then the copy into the real
            // child must fail.
            if setup
                .iter()
                .any(|l| l.starts_with("ERROR") && !is_fk_error(l))
            {
                return (
                    OraCompRes::Error,
                    "a setup statement failed, and the pairs have different numbers of rows",
                );
            }
            return (
                OraCompRes::Fail,
                "an INSERT into the real pair failed: it has fewer rows than the shadow pair",
            );
        }
        // The real pair gets its rows from the shadow pair. Thus equal
        // counts show that the two pairs hold the same rows, also when a
        // statement before the `setup` row failed. Usually this statement
        // copies rows from a base table that the test case did not
        // create. The pairs then hold only the extra rows.
        checked_setup = &setup[row..];
    }
    if [checked_setup, model, after]
        .iter()
        .any(|b| first_error(b).is_some())
    {
        return (
            OraCompRes::Error,
            "a statement other than the test statement failed",
        );
    }
    let before = state_rows(setup);
    let predicted = state_rows(model);
    let real = state_rows(after);
    if [&before, &predicted, &real]
        .iter()
        .any(|rows| rows.len() > MAX_COMPARED_ROWS)
    {
        return (OraCompRes::Error, "too many rows to compare");
    }
    let Some(orphans) = model_count(model, "model:orphans") else {
        return (OraCompRes::Error, "the model has no orphan count");
    };
    if model_count(model, "model:ambiguous").unwrap_or(0) > 0 {
        return (
            OraCompRes::Error,
            "a new key is the old key of another changed row: the result depends on the row order",
        );
    }
    let restrict = model_count(model, "model:restrict").unwrap_or(0);
    let model_fails = orphans > 0 || restrict > 0;
    match (model_fails, first_error(test)) {
        (false, None) if same_rows(&predicted, &real) => {
            (OraCompRes::Pass, "the rows are the rows of the model")
        }
        (false, None) => (
            OraCompRes::Fail,
            "the rows after the test statement are not the rows of the model",
        ),
        (false, Some(error)) if is_fk_error(error) => (
            OraCompRes::Fail,
            "an FK error, but the model predicts no error",
        ),
        (false, Some(_)) => (
            OraCompRes::Fail,
            "the test statement failed, but it did not fail on the shadow pair",
        ),
        (true, None) => (
            OraCompRes::Fail,
            "no error, but the model predicts an FK error",
        ),
        (true, Some(error)) if is_fk_error(error) => {
            if same_rows(&before, &real) {
                (OraCompRes::Pass, "the predicted FK error")
            } else {
                (
                    OraCompRes::Fail,
                    "the predicted FK error, but the rows changed",
                )
            }
        }
        (true, Some(_)) => (
            OraCompRes::Error,
            "the model predicts an FK error, but the test statement failed with another error",
        ),
    }
}

/// The position of the `setup` row in block 0, and the four counts of
/// this row: the real parent, the shadow parent, the real child and the
/// shadow child.
fn setup_counts(lines: &[String]) -> Option<(usize, [i64; 4])> {
    let row = lines.iter().position(|l| l.starts_with("setup "))?;
    let values: Vec<i64> = lines[row]
        .split_whitespace()
        .skip(1)
        .filter_map(|v| v.parse().ok())
        .collect();
    Some((row, values.try_into().ok()?))
}

fn first_error(lines: &[String]) -> Option<&str> {
    lines
        .iter()
        .map(|l| l.as_str())
        .find(|l| l.starts_with("ERROR"))
}

fn is_fk_error(line: &str) -> bool {
    line.to_ascii_lowercase().contains(FK_ERROR_TEXT)
}

/// The value of a count row of the model (`model:orphans 2`).
fn model_count(lines: &[String], name: &str) -> Option<i64> {
    lines.iter().find_map(|l| {
        let mut parts = l.split_whitespace();
        if parts.next()? != name {
            return None;
        }
        parts.next()?.parse().ok()
    })
}

/// The state rows of a block: the rows that are not a count, the setup
/// row or an error.
fn state_rows(lines: &[String]) -> Vec<String> {
    lines
        .iter()
        .filter(|l| !l.starts_with("model:") && !l.starts_with("setup ") && !l.starts_with("ERROR"))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlright_mutator::ir_wrapper;

    fn mutator_with_tables(seed: u64) -> Mutator {
        let mut m = Mutator::new(seed);
        for (table, columns) in [
            (
                "v0",
                vec![("c1", "INT"), ("c2", "date"), ("c3", "text"), ("c4", "INT")],
            ),
            ("v1", vec![("c5", "date"), ("c6", "INT"), ("c7", "uuid")]),
            ("v2", vec![("c8", "NUMERIC(10, 2)"), ("c9", "varchar(20)")]),
        ] {
            m.ctx.v_table_names.push(table.to_string());
            m.ctx.m_tables.insert(
                table.to_string(),
                columns.iter().map(|(c, _)| c.to_string()).collect(),
            );
            for (c, ty) in columns {
                m.ctx
                    .m_column2typename
                    .insert(c.to_string(), ty.to_string());
            }
        }
        m.ctx.v_int_literals = vec![1, 2, 3];
        m.ctx.v_string_literals = vec!["2020-01-01".into(), "a".into(), "it's".into()];
        m
    }

    fn forms(sql: &str, seed: u64, dialect: Dialect) -> Vec<String> {
        let mut m = mutator_with_tables(seed);
        let mut q = parse_query(sql).unwrap();
        let stmt = ir_wrapper::get_first_stmt_from_root(&q.tree, q.root).unwrap();
        Fkey::new(dialect)
            .post_fix_transform_select_stmt(&mut m, &mut q.tree, stmt, 0)
            .iter()
            .map(|f| f.to_string(f.root.unwrap()))
            .collect()
    }

    #[test]
    fn makes_four_forms_that_parse_again() {
        let mut seen_update = false;
        let mut seen_upsert = false;
        let mut seen_two_columns = false;
        for seed in 1..200 {
            for dialect in [Dialect::Postgres, Dialect::Sqlite] {
                let texts = forms(
                    "SELECT c3 FROM v0 AS a0 WHERE a0.c1 > 1 OR c4 = 2;",
                    seed,
                    dialect,
                );
                assert_eq!(texts.len(), FORM_COUNT, "seed {seed}");
                for text in &texts {
                    assert!(parse_query(&format!("{text};")).is_some(), "{text}");
                    assert!(!text.contains("it's"), "{text}");
                }
                assert!(texts[0].contains("SELECT 'setup'"), "{}", texts[0]);
                assert!(texts[1].contains("'model:orphans'"), "{}", texts[1]);
                // An UPDATE of the child has its own filter, and an
                // INSERT with VALUES (into the child, or an UPSERT on the
                // parent) has none. Else the WHERE clause has the
                // predicate or the key of an extra row.
                let own_filter = texts[2].contains("a SET r") || texts[2].contains("VALUES");
                let key = texts[2]
                    .split("WHERE a0 . c")
                    .nth(1)
                    .is_some_and(|rest| rest.get(1..).is_some_and(|r| r.starts_with(" = ")));
                assert!(
                    own_filter || key || texts[2].contains("a0 . c1 > 1 OR c4 = 2"),
                    "{}",
                    texts[2]
                );
                assert!(texts[3].starts_with("SELECT 'p'"), "{}", texts[3]);
                assert!(
                    !texts[0].contains("c8"),
                    "numeric is not a key: {}",
                    texts[0]
                );
                seen_update |= texts[2].starts_with("UPDATE");
                seen_upsert |= texts[2].contains("ON CONFLICT ( c");
                seen_two_columns |= texts[0].contains("r1");
            }
        }
        assert!(seen_update);
        assert!(seen_upsert);
        assert!(seen_two_columns);
    }

    #[test]
    fn a_serial_parent_column_has_no_sequence_on_postgres() {
        let mut seen = 0;
        for seed in 1..20 {
            for dialect in [Dialect::Postgres, Dialect::Sqlite] {
                let mut m = mutator_with_tables(seed);
                m.ctx.v_table_names.push("v3".into());
                m.ctx
                    .m_tables
                    .insert("v3".into(), vec!["c10".into(), "c11".into(), "c12".into()]);
                for (c, ty) in [("c10", "INT"), ("c11", "SERIAL"), ("c12", "bigserial")] {
                    m.ctx.m_column2typename.insert(c.into(), ty.into());
                }
                let mut q = parse_query("SELECT c10 FROM v3 WHERE c10 > 1;").unwrap();
                let stmt = ir_wrapper::get_first_stmt_from_root(&q.tree, q.root).unwrap();
                let forms =
                    Fkey::new(dialect).post_fix_transform_select_stmt(&mut m, &mut q.tree, stmt, 0);
                let Some(setup) = forms.first().map(|f| f.to_string(f.root.unwrap())) else {
                    continue;
                };
                // The printer writes type names in uppercase.
                let parent = setup
                    .split(';')
                    .find(|s| s.trim_start().starts_with("CREATE TABLE"))
                    .unwrap()
                    .to_lowercase();
                seen += 1;
                if dialect == Dialect::Postgres {
                    assert!(!parent.contains("serial"), "{parent}");
                    assert!(
                        parent.contains("c11 int,") && parent.contains("c12 bigint"),
                        "{parent}"
                    );
                } else {
                    assert!(
                        parent.contains("c11 serial") && parent.contains("c12 bigserial"),
                        "{parent}"
                    );
                }
            }
        }
        assert!(seen > 10, "{seen}");
    }

    #[test]
    fn only_postgres_mode_resets_the_role() {
        for seed in 1..20 {
            for dialect in [Dialect::Postgres, Dialect::Sqlite] {
                let texts = forms(
                    "SELECT c3 FROM v0 AS a0 WHERE a0.c1 > 1 OR c4 = 2;",
                    seed,
                    dialect,
                );
                let Some(setup) = texts.first() else {
                    continue;
                };
                // The printer writes `role` in lowercase.
                let reset = setup.to_lowercase().starts_with("reset role;");
                assert_eq!(reset, dialect == Dialect::Postgres, "{setup}");
            }
        }
    }

    #[test]
    fn postgres_mode_makes_no_action_on_a_date_key() {
        for seed in 1..300 {
            let texts = forms("SELECT c5 FROM v1 WHERE c6 > 1;", seed, Dialect::Postgres);
            let Some(setup) = texts.first() else {
                continue;
            };
            if setup.contains("r0 date") && !setup.contains("r1") {
                for action in ["CASCADE", "SET NULL", "SET DEFAULT"] {
                    assert!(!setup.contains(action), "{setup}");
                }
            }
        }
    }

    #[test]
    fn gives_no_forms_for_an_unknown_table_or_a_table_without_key_type() {
        assert!(forms("SELECT c1 FROM v9 WHERE c1 > 1;", 1, Dialect::Postgres).is_empty());
        assert!(
            forms("SELECT c8 FROM v2 WHERE c8 > 1;", 1, Dialect::Postgres)
                .iter()
                .all(|f| !f.contains("c8 NUMERIC") || f.contains("c9"))
        );
    }

    fn example() -> Scenario {
        let column = |name: &str, ty: &str| Column {
            name: name.into(),
            type_name: ty.into(),
            declared_type: ty.into(),
            group: crate::schema::group_of(ty),
            selectable: true,
        };
        Scenario {
            prefix: "fk0".into(),
            table: "v0".into(),
            alias: None,
            predicate: "v0.c1 > 1".into(),
            rows: Vec::new(),
            fresh: vec!["'2020-01-04'".into()],
            columns: vec![
                column("c1", "int"),
                column("c2", "date"),
                column("c3", "text"),
            ],
            keys: vec![Key {
                parent: "c2".into(),
                child: "r0".into(),
                type_name: "date".into(),
                key_type: KeyType::Date,
                source: "c4".into(),
                default: None,
            }],
            primary_key: true,
            parent_column_constraint: true,
            child_column_constraint: true,
            names_parent_columns: true,
            null_parent_keys: false,
            source: "v1".into(),
            payload: Some(Payload {
                type_name: "int".into(),
                source: "c5".into(),
            }),
            on_delete: FkAction::SetNull,
            on_update: FkAction::Cascade,
            explicit_no_action: false,
            index: false,
            reset_role: false,
            integer_truth_values: false,
            test: Test::DeleteParent,
        }
    }

    #[test]
    fn a_true_key_is_one_in_the_sqlite_model() {
        // In SQLite, `4 IS NOT TRUE` is false. With `TRUE` in the model,
        // the CASCADE of the model kept the child of a key 4, and turso and
        // SQLite then gave the same false Fail.
        let mut s = example();
        s.keys[0].type_name = "boolean".into();
        s.keys[0].key_type = KeyType::Bool;
        s.test = Test::UpdateParent(vec![Assignment {
            column: "c2".into(),
            value: "TRUE".into(),
            constant: true,
        }]);
        s.integer_truth_values = true;
        let [_, model, test, _] = s.forms();
        assert!(model.contains("v0.c2 IS DISTINCT FROM (1)"), "{model}");
        assert!(!model.contains("IS DISTINCT FROM (TRUE)"), "{model}");
        assert!(test.contains("SET c2 = TRUE"), "{test}");
        s.integer_truth_values = false;
        let [_, model, _, _] = s.forms();
        assert!(model.contains("v0.c2 IS DISTINCT FROM (TRUE)"), "{model}");
        assert_eq!(integer_truth_value("false"), "0");
        assert_eq!(integer_truth_value("v0.c3"), "v0.c3");
    }

    #[test]
    fn prints_the_forms_of_the_example_of_the_design() {
        let [setup, model, test, after] = example().forms();
        assert_eq!(
            setup,
            "CREATE TABLE fk0p (c1 int, c2 date PRIMARY KEY, c3 text); \
             CREATE TABLE fk0c (r0 date REFERENCES fk0p (c2) ON DELETE SET NULL ON UPDATE CASCADE, n0 int); \
             CREATE TABLE fk0ps (c1 int, c2 date PRIMARY KEY, c3 text); \
             CREATE TABLE fk0cs (r0 date, n0 int); \
             INSERT INTO fk0ps SELECT v0.c1, v0.c2, v0.c3 FROM v0 WHERE v0.c2 IS NOT NULL LIMIT 50 ON CONFLICT DO NOTHING; \
             INSERT INTO fk0cs SELECT v1.c4, v1.c5 FROM v1 WHERE v1.c4 IS NULL OR EXISTS (SELECT 1 FROM fk0ps WHERE fk0ps.c2 = v1.c4) LIMIT 50; \
             INSERT INTO fk0p SELECT * FROM fk0ps; \
             INSERT INTO fk0c SELECT * FROM fk0cs; \
             SELECT 'setup', (SELECT count(*) FROM fk0p), (SELECT count(*) FROM fk0ps), (SELECT count(*) FROM fk0c), (SELECT count(*) FROM fk0cs); \
             SELECT 'p', c1, c2, c3, c1 IS NULL, c2 IS NULL, c3 IS NULL FROM fk0p; \
             SELECT 'c', r0, n0, r0 IS NULL, n0 IS NULL FROM fk0c"
        );
        assert_eq!(
            model,
            "UPDATE fk0cs SET r0 = NULL WHERE EXISTS (SELECT 1 FROM fk0ps AS v0 WHERE (v0.c1 > 1) AND v0.c2 = fk0cs.r0); \
             DELETE FROM fk0ps AS v0 WHERE v0.c1 > 1; \
             SELECT 'model:orphans', count(*) FROM fk0cs WHERE fk0cs.r0 IS NOT NULL AND NOT EXISTS (SELECT 1 FROM fk0ps WHERE fk0ps.c2 = fk0cs.r0); \
             SELECT 'p', c1, c2, c3, c1 IS NULL, c2 IS NULL, c3 IS NULL FROM fk0ps; \
             SELECT 'c', r0, n0, r0 IS NULL, n0 IS NULL FROM fk0cs"
        );
        assert_eq!(test, "DELETE FROM fk0p AS v0 WHERE v0.c1 > 1");
        assert_eq!(
            after,
            "SELECT 'p', c1, c2, c3, c1 IS NULL, c2 IS NULL, c3 IS NULL FROM fk0p; \
             SELECT 'c', r0, n0, r0 IS NULL, n0 IS NULL FROM fk0c"
        );
    }

    #[test]
    fn prints_the_extra_rows_and_an_insert_with_values() {
        let mut s = example();
        s.rows = vec![vec!["'2020-01-01'".into()], vec!["'2020-01-02'".into()]];
        s.test = Test::InsertRows(vec![vec!["'2020-01-04'".into()], vec!["NULL".into()]]);
        let [setup, model, test, _] = s.forms();
        assert!(
            setup.contains(
                "ON CONFLICT DO NOTHING; \
                 INSERT INTO fk0ps (c2) VALUES ('2020-01-01'), ('2020-01-02') ON CONFLICT DO NOTHING; \
                 INSERT INTO fk0cs SELECT"
            ),
            "{setup}"
        );
        assert!(
            setup.contains(
                "LIMIT 50; \
                 INSERT INTO fk0cs (r0) VALUES ('2020-01-01'), ('2020-01-01'), ('2020-01-02'), (NULL); \
                 INSERT INTO fk0p SELECT * FROM fk0ps"
            ),
            "{setup}"
        );
        assert_eq!(test, "INSERT INTO fk0c (r0) VALUES ('2020-01-04'), (NULL)");
        assert!(
            model.starts_with(
                "INSERT INTO fk0cs (r0) VALUES ('2020-01-04'), (NULL); SELECT 'model:orphans'"
            ),
            "{model}"
        );
    }

    #[test]
    fn finds_a_system_column_in_a_predicate() {
        assert!(names_system_column("xmax = 0"));
        assert!(names_system_column("( v0 . XMIN IN ( 0, 5 ) ) AND c1 > 1"));
        assert!(!names_system_column("v0 . c1 > 1 AND xmax2 = 0"));
        // tursopg reads `oid` as the rowid, and PostgreSQL refuses it.
        assert!(names_system_column("oid IN ( '1', 92.843183 )"));
        assert!(names_system_column("v0 . _ROWID_ = 1 OR v0 . rowid > 2"));
        assert!(!names_system_column("c1 > 1 AND oid2 = 0"));
        assert!(forms(
            "SELECT c3 FROM v0 WHERE ctid = '(0,1)';",
            1,
            Dialect::Postgres
        )
        .is_empty());
    }

    #[test]
    fn reads_the_length_limit_of_a_varchar() {
        assert_eq!(max_length("varchar(5)"), Some(5));
        assert_eq!(max_length("CHARACTER VARYING (12)"), Some(12));
        assert_eq!(max_length("varchar"), None);
        assert_eq!(max_length("text"), None);
    }

    #[test]
    fn prints_the_model_of_an_update_with_cascade_and_restrict() {
        let mut s = example();
        s.alias = Some("a0".into());
        s.predicate = "a0.c1 > 1".into();
        s.test = Test::UpdateParent(vec![Assignment {
            column: "c2".into(),
            value: "a0.c2".into(),
            constant: false,
        }]);
        let model = s.model();
        assert!(model.starts_with(
            "SELECT 'model:ambiguous', count(*) FROM fk0ps AS a0 WHERE (a0.c1 > 1) AND (a0.c2 IS DISTINCT FROM (a0.c2)) AND EXISTS \
             (SELECT 1 FROM (SELECT a0.c2 AS o0 FROM fk0ps AS a0 WHERE (a0.c1 > 1) AND (a0.c2 IS DISTINCT FROM (a0.c2))) AS fk0o WHERE fk0o.o0 = (a0.c2)); \
             UPDATE fk0cs SET r0 = (SELECT a0.c2 FROM fk0ps AS a0 WHERE a0.c2 = fk0cs.r0) WHERE EXISTS \
             (SELECT 1 FROM fk0ps AS a0 WHERE (a0.c1 > 1) AND (a0.c2 IS DISTINCT FROM (a0.c2)) AND a0.c2 = fk0cs.r0); \
             UPDATE fk0ps AS a0 SET c2 = a0.c2 WHERE a0.c1 > 1; "),
            "{model}"
        );
        s.on_update = FkAction::Restrict;
        let model = s.model();
        assert!(
            model.starts_with("SELECT 'model:restrict', count(*) FROM fk0cs WHERE EXISTS"),
            "{model}"
        );
        assert!(!model.contains("UPDATE fk0cs"), "{model}");
    }

    #[test]
    fn prints_an_upsert_on_the_parent_and_its_model() {
        let mut s = example();
        s.alias = Some("a0".into());
        s.predicate = "a0.c1 > 1".into();
        s.test = Test::UpsertParent {
            row: vec!["'2020-01-01'".into()],
            sets: vec![Assignment {
                column: "c2".into(),
                value: "'2020-01-04'".into(),
                constant: true,
            }],
        };
        assert_eq!(
            s.test_statement(Side::Real),
            "INSERT INTO fk0p AS a0 (c2) VALUES ('2020-01-01') ON CONFLICT (c2) \
             DO UPDATE SET c2 = '2020-01-04'"
        );
        // The model changes the children of the parent row with the key
        // of the VALUES row, and then runs the same UPSERT on the shadow
        // parent. The predicate of the oracle SELECT has no part in it.
        let model = s.model();
        assert!(
            model.contains(
                "UPDATE fk0cs SET r0 = '2020-01-04' WHERE EXISTS (SELECT 1 FROM fk0ps AS a0 \
                 WHERE (a0.c2 = '2020-01-01') AND (a0.c2 IS DISTINCT FROM ('2020-01-04')) \
                 AND a0.c2 = fk0cs.r0); INSERT INTO fk0ps AS a0 (c2) VALUES ('2020-01-01') \
                 ON CONFLICT (c2) DO UPDATE SET c2 = '2020-01-04'; "
            ),
            "{model}"
        );
        assert!(!model.contains("a0.c1 > 1"), "{model}");
    }

    fn lines(text: &str) -> Vec<String> {
        text.lines().map(|l| l.to_string()).collect()
    }

    /// The output of the example of the design, with the predicted state
    /// of the model.
    const SETUP: &str = "setup 3 3 4 4 \np 1 2020-01-01 a 0 0 0 \np 2 2021-01-01 b 0 0 0 \np 4 2021-01-02 d 0 0 0 \nc 2020-01-01 10 0 0 \nc 2021-01-01 20 0 0 \nc 30 1 0 \nc 2021-01-02 40 0 0 ";
    const MODEL: &str = "model:orphans 0 \np 1 2020-01-01 a 0 0 0 \nc 2020-01-01 10 0 0 \nc 20 1 0 \nc 30 1 0 \nc 40 1 0 ";
    const AFTER_PASS: &str =
        "p 1 2020-01-01 a 0 0 0 \nc 2020-01-01 10 0 0 \nc 30 1 0 \nc 20 1 0 \nc 40 1 0 ";

    fn verdict(setup: &str, model: &str, test: &str, after: &str) -> OraCompRes {
        let blocks = [lines(setup), lines(model), lines(test), lines(after)];
        judge([&blocks[0], &blocks[1], &blocks[2], &blocks[3]]).0
    }

    #[test]
    fn the_rows_of_the_model_pass() {
        assert_eq!(verdict(SETUP, MODEL, "", AFTER_PASS), OraCompRes::Pass);
    }

    #[test]
    fn a_false_error_of_an_action_fails() {
        // Finding 25: tursopg fails the SET NULL action on a date key.
        let test = "ERROR:  invalid input syntax for type date: \"7671\"";
        let after: String = SETUP.lines().skip(1).collect::<Vec<_>>().join("\n");
        assert_eq!(verdict(SETUP, MODEL, test, &after), OraCompRes::Fail);
    }

    #[test]
    fn wrong_child_rows_fail() {
        let after = AFTER_PASS.replace("c 20 1 0", "c 2021-01-01 20 0 0");
        assert_eq!(verdict(SETUP, MODEL, "", &after), OraCompRes::Fail);
    }

    #[test]
    fn the_predicted_fk_error_passes_and_a_missing_check_fails() {
        let model = MODEL.replace("model:orphans 0", "model:orphans 2");
        let after: String = SETUP.lines().skip(1).collect::<Vec<_>>().join("\n");
        let error = "ERROR:  update or delete on table \"fk0p\" violates foreign key constraint \"fk0c_r0_fkey\" on table \"fk0c\"";
        assert_eq!(verdict(SETUP, &model, error, &after), OraCompRes::Pass);
        assert_eq!(
            verdict(
                SETUP,
                &model,
                "ERROR:  FOREIGN KEY constraint failed",
                &after
            ),
            OraCompRes::Pass
        );
        assert_eq!(verdict(SETUP, &model, "", AFTER_PASS), OraCompRes::Fail);
        // The error came, but the statement was not rolled back.
        assert_eq!(verdict(SETUP, &model, error, AFTER_PASS), OraCompRes::Fail);
        // Another error than the predicted one proves nothing.
        assert_eq!(
            verdict(SETUP, &model, "ERROR:  division by zero", &after),
            OraCompRes::Error
        );
        let restrict = MODEL.replace("model:orphans 0", "model:restrict 1 \nmodel:orphans 0");
        assert_eq!(verdict(SETUP, &restrict, "", AFTER_PASS), OraCompRes::Fail);
        assert_eq!(verdict(SETUP, &restrict, error, &after), OraCompRes::Pass);
    }

    #[test]
    fn an_error_outside_the_test_statement_is_not_compared() {
        let model = format!("ERROR:  division by zero\n{MODEL}");
        assert_eq!(verdict(SETUP, &model, "", AFTER_PASS), OraCompRes::Error);
        let ambiguous = format!("model:ambiguous 1 \n{MODEL}");
        assert_eq!(
            verdict(SETUP, &ambiguous, "", AFTER_PASS),
            OraCompRes::Error
        );
        assert_eq!(verdict(SETUP, "", "", AFTER_PASS), OraCompRes::Error);
    }

    #[test]
    fn a_setup_insert_that_fails_on_the_real_pair_fails() {
        let setup = format!(
            "ERROR:  insert or update on table \"fk0c\" violates foreign key constraint\n{}",
            SETUP.replace("setup 3 3 4 4", "setup 3 3 0 4")
        );
        assert_eq!(verdict(&setup, MODEL, "", AFTER_PASS), OraCompRes::Fail);
    }

    #[test]
    fn a_failed_shadow_insert_does_not_fail() {
        // The extra parents fail a CHECK, the extra children do not: the
        // copy into the real child must fail.
        let setup = format!(
            "ERROR:  new row for relation \"fk0ps\" violates check constraint \"d_check\"\n\
             ERROR:  insert or update on table \"fk0c\" violates foreign key constraint\n{}",
            SETUP.replace("setup 3 3 4 4", "setup 3 3 0 4")
        );
        assert_eq!(verdict(&setup, MODEL, "", AFTER_PASS), OraCompRes::Error);
    }

    #[test]
    fn a_failed_copy_from_a_base_table_is_compared() {
        // The test case did not create its base table v0. The counts are
        // equal, thus the two pairs hold the same rows.
        let setup = format!("ERROR:  no such table: v0\nERROR:  no such table: v0\n{SETUP}");
        assert_eq!(verdict(&setup, MODEL, "", AFTER_PASS), OraCompRes::Pass);
        let after = AFTER_PASS.replace("c 20 1 0", "c 2021-01-01 20 0 0");
        assert_eq!(verdict(&setup, MODEL, "", &after), OraCompRes::Fail);
        // An error after the `setup` row is in a state SELECT.
        let state = format!("{SETUP}\nERROR:  division by zero");
        assert_eq!(verdict(&state, MODEL, "", AFTER_PASS), OraCompRes::Error);
        // Without the `setup` row, the pairs can be missing.
        let missing = "ERROR:  no such table: fk0p";
        assert_eq!(verdict(missing, MODEL, "", AFTER_PASS), OraCompRes::Error);
    }

    #[test]
    fn reads_the_blocks_of_each_oracle_select() {
        let output = format!(
            "-- SQLRIGHT INPUT 0\nBEGIN VERI 0 \n{SETUP}\nEND VERI 0 \nBEGIN VERI 1 \n{MODEL}\nEND VERI 1 \n\
             BEGIN VERI 2 \nEND VERI 2 \nBEGIN VERI 3 \n{AFTER_PASS}\nEND VERI 3 \n\
             BEGIN VERI 0 \n{SETUP}\nEND VERI 0 \nBEGIN VERI 1 \n{MODEL}\nEND VERI 1 \n\
             BEGIN VERI 2 \nERROR:  invalid input syntax for type date: \"7671\"\nEND VERI 2 \nBEGIN VERI 3 \n{AFTER_PASS}\nEND VERI 3 \n"
        );
        let mut all = AllCompRes {
            res_str: output,
            ..Default::default()
        };
        crate::result::compare_query_result(&Fkey::new(Dialect::Postgres), &mut all);
        assert_eq!(all.v_res.len(), 2);
        assert_eq!(all.v_res[0].comp_res, OraCompRes::Pass);
        assert_eq!(all.v_res[1].comp_res, OraCompRes::Fail);
        assert!(all.v_res[1].res_str_2.contains("invalid input syntax"));
        assert_eq!(all.final_res, Some(OraCompRes::Fail));
    }

    #[test]
    fn recognizes_literals_of_the_key_types() {
        assert!(KeyType::Date.accepts("2020-01-01"));
        assert!(!KeyType::Date.accepts("2020-1-01"));
        assert!(KeyType::Time.accepts("10:00:00"));
        assert!(KeyType::Timestamp.accepts("2020-01-01 10:00:00"));
        assert!(KeyType::Uuid.accepts("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11"));
        assert!(!KeyType::Text.accepts("it's"));
        assert_eq!(key_type("numeric"), None);
        assert_eq!(key_type("character varying"), Some(KeyType::Varchar));
    }
}
