//! The tables of a test case as the oracles see them: the names, the
//! columns and the declared types that the instantiation context knows.
//! LATERAL and FKEY build their queries from these tables.

use sqlright_mutator::fix::FixContext;

/// The values of two columns of the same group compare without a
/// conversion that depends on the form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Group {
    Number,
    Text,
    Bool,
    Date,
    Timestamp,
    Time,
    Other,
}

#[derive(Debug, Clone)]
pub(crate) struct Column {
    pub(crate) name: String,
    /// The type name as the column definition writes it, with its
    /// parameters (`NUMERIC(10, 2)`).
    pub(crate) type_name: String,
    /// The type name without its parameters, for the column definition
    /// list of `json_to_recordset`.
    pub(crate) declared_type: String,
    pub(crate) group: Group,
    /// False when the JSON form cannot return the exact values of the
    /// column (`NUMERIC` loses its scale, `UUID` cannot go into JSON).
    pub(crate) selectable: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct Table {
    pub(crate) name: String,
    pub(crate) columns: Vec<Column>,
}

/// The tables of the test case whose columns have a known type.
pub(crate) fn tables_of(ctx: &FixContext) -> Vec<Table> {
    let mut tables = Vec::new();
    for name in &ctx.v_table_names {
        if ctx.v_table_without_column_types.contains(name) {
            continue;
        }
        let Some(cols) = ctx.m_tables.get(name) else {
            continue;
        };
        let columns: Vec<Column> = cols
            .iter()
            .filter_map(|c| ctx.m_column2typename.get(c).map(|ty| column_of(c, ty)))
            .collect();
        if !columns.is_empty() {
            tables.push(Table {
                name: name.clone(),
                columns,
            });
        }
    }
    tables
}

fn column_of(name: &str, typename: &str) -> Column {
    let declared_type = base_type_name(typename);
    Column {
        name: name.to_string(),
        type_name: typename.to_string(),
        group: group_of(&declared_type),
        selectable: survives_json(&declared_type),
        declared_type,
    }
}

pub(crate) fn group_of(type_name: &str) -> Group {
    match type_name {
        "int" | "integer" | "int2" | "int4" | "int8" | "smallint" | "bigint" | "tinyint"
        | "mediumint" | "serial" | "bigserial" | "smallserial" | "numeric" | "decimal" | "real"
        | "float" | "float4" | "float8" | "double" | "double precision" => Group::Number,
        "text" | "varchar" | "character varying" | "char" | "character" | "bpchar" | "nchar"
        | "nvarchar" | "name" | "citext" | "clob" => Group::Text,
        "boolean" | "bool" => Group::Bool,
        "date" => Group::Date,
        "timestamp"
        | "timestamp without time zone"
        | "timestamptz"
        | "timestamp with time zone" => Group::Timestamp,
        "time" | "time without time zone" | "timetz" | "time with time zone" => Group::Time,
        _ => Group::Other,
    }
}

/// True when a value of the type comes back unchanged from JSON (tested
/// on tursopg: `NUMERIC` loses its scale, `CHAR` has a modifier always,
/// `UUID` and `JSONB` cannot go into JSON).
pub(crate) fn survives_json(type_name: &str) -> bool {
    matches!(
        type_name,
        "int"
            | "integer"
            | "int2"
            | "int4"
            | "int8"
            | "smallint"
            | "bigint"
            | "real"
            | "float4"
            | "float8"
            | "double precision"
            | "text"
            | "varchar"
            | "character varying"
            | "boolean"
            | "bool"
            | "date"
            | "timestamp"
            | "timestamp without time zone"
            | "time"
            | "time without time zone"
    )
}

/// The type name without parameters, in lowercase with single spaces:
/// `NUMERIC(10, 2)` gives `numeric`. An array keeps its brackets:
/// `VARCHAR(3)[]` gives `varchar[]`, which is not the type `varchar`.
pub(crate) fn base_type_name(typename: &str) -> String {
    let (no_params, after_params) = match typename.find('(') {
        Some(pos) => typename.split_at(pos),
        None => (typename, ""),
    };
    let mut name = no_params
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    if after_params.contains('[') {
        name.push_str("[]");
    }
    name
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_types() {
        assert_eq!(base_type_name("NUMERIC(10, 2)"), "numeric");
        assert_eq!(base_type_name("double  precision"), "double precision");
        assert_eq!(group_of("numeric"), Group::Number);
        assert_eq!(group_of("varchar"), Group::Text);
        assert_eq!(group_of("uuid"), Group::Other);
        assert!(survives_json("int"));
        assert!(!survives_json("numeric"));
        assert!(!survives_json("char"));
        assert!(!survives_json("uuid"));
    }

    #[test]
    fn an_array_of_a_type_with_parameters_is_not_the_type() {
        assert_eq!(base_type_name("VARCHAR ( 3 ) [ ]"), "varchar[]");
        assert_eq!(base_type_name("NUMERIC(10, 2)[]"), "numeric[]");
        let c = column_of("c4", "VARCHAR ( 3 ) [ ]");
        assert_eq!(c.group, Group::Other);
        assert!(!c.selectable);
    }

    #[test]
    fn a_column_keeps_its_type_name_as_written() {
        let c = column_of("c1", "NUMERIC(10, 2)");
        assert_eq!(c.type_name, "NUMERIC(10, 2)");
        assert_eq!(c.declared_type, "numeric");
    }
}
