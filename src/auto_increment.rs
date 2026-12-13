// Copyright 2024 KipData/KiteSQL
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! MySQL's `AUTO_INCREMENT` on KiteSQL's identity columns.
//!
//! KiteSQL reads `AUTO_INCREMENT` as an identity column: a per-table counter fills a NULL or omitted
//! value, an explicit larger value moves the counter, values are never reused. This dialect also
//! generates for 0 ([`SqlDialect::identity_zero_generates`]) and rewrites `CREATE TABLE` so MySQL's
//! spellings reach it:
//!
//! - `SERIAL`, which MySQL defines as `BIGINT UNSIGNED NOT NULL AUTO_INCREMENT UNIQUE`, becomes a
//!   `BIGINT` identity column that is NOT NULL and UNIQUE.
//! - Identity columns must be signed integers, so an unsigned type is rewritten to its signed
//!   counterpart (`INT UNSIGNED AUTO_INCREMENT` is an `INT` identity column: the largest value is
//!   2^31 - 1, not 2^32 - 1).
//! - An auto column must be a key (MySQL error 1075), and a table has at most one.
//! - The table option `AUTO_INCREMENT = n` is accepted and dropped: KiteSQL has no way to start a
//!   counter at `n` in `CREATE TABLE`. An embedding that needs it can insert `n - 1` and delete the
//!   row, since an explicit value moves the counter and values are never reused.
//!
//! `LAST_INSERT_ID()` is not provided here: KiteSQL does not report the generated value of a
//! statement, so the embedding has to track it.

#![allow(dead_code)]

use kite_sql::errors::DatabaseError;
use sqlparser::ast::{
    ColumnDef, ColumnOption, ColumnOptionDef, CreateTable, CreateTableOptions, DataType, Expr,
    GeneratedAs, KeyOrIndexDisplay, NullsDistinctOption, ObjectNamePart, SqlOption,
    TableConstraint, UniqueConstraint, Value,
};

/// MySQL error 1171.
const NULLABLE_AUTO_COLUMN: &str =
    "All parts of a PRIMARY KEY must be NOT NULL; if you need NULL in a key, use UNIQUE instead";

/// MySQL error 1075.
const ONE_AUTO_COLUMN_AS_KEY: &str =
    "Incorrect table definition; there can be only one auto column and it must be defined as a key";

fn is_auto_increment(option: &ColumnOption) -> bool {
    matches!(option, ColumnOption::DialectSpecific(tokens)
        if tokens.len() == 1 && tokens[0].to_string().eq_ignore_ascii_case("AUTO_INCREMENT"))
}

fn is_serial(data_type: &DataType) -> bool {
    matches!(data_type, DataType::Custom(name, modifiers)
        if modifiers.is_empty()
            && name.0.len() == 1
            && matches!(&name.0[0], ObjectNamePart::Identifier(ident)
                if ident.value.eq_ignore_ascii_case("serial")))
}

/// Removes the `AUTO_INCREMENT = n` table option; returns n (MySQL ignores 0).
fn take_start(options: &mut CreateTableOptions) -> Result<Option<i64>, DatabaseError> {
    let (CreateTableOptions::Plain(options) | CreateTableOptions::With(options)) = options else {
        return Ok(None);
    };
    let mut start = None;
    let mut error = None;
    options.retain(|option| match option {
        SqlOption::KeyValue { key, value } if key.value.eq_ignore_ascii_case("AUTO_INCREMENT") => {
            match value {
                Expr::Value(v) => match &v.value {
                    Value::Number(n, _) => match n.parse::<i64>() {
                        Ok(n) => start = Some(n),
                        Err(_) => error = Some(n.clone()),
                    },
                    other => error = Some(other.to_string()),
                },
                other => error = Some(other.to_string()),
            }
            false
        }
        _ => true,
    });
    if let Some(value) = error {
        return Err(DatabaseError::InvalidValue(format!(
            "invalid AUTO_INCREMENT table option: {value}"
        )));
    }
    // MySQL ignores AUTO_INCREMENT = 0.
    Ok(start.filter(|n| *n > 0))
}

fn first_key_column(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Identifier(ident) => Some(ident.value.as_str()),
        Expr::CompoundIdentifier(idents) => idents.last().map(|ident| ident.value.as_str()),
        _ => None,
    }
}

/// Whether `column` leads some index of the table (MySQL requires it of an auto column).
fn is_key(column: &ColumnDef, constraints: &[TableConstraint]) -> bool {
    let column_key = column.options.iter().any(|option| {
        matches!(
            option.option,
            ColumnOption::PrimaryKey(_) | ColumnOption::Unique(_)
        )
    });
    column_key
        || constraints.iter().any(|constraint| {
            let first = match constraint {
                TableConstraint::PrimaryKey(c) => c.columns.first(),
                TableConstraint::Unique(c) => c.columns.first(),
                TableConstraint::Index(c) => c.columns.first(),
                _ => None,
            };
            first
                .and_then(|c| first_key_column(&c.column.expr))
                .is_some_and(|name| name.eq_ignore_ascii_case(&column.name.value))
        })
}

fn identity() -> ColumnOptionDef {
    ColumnOptionDef {
        name: None,
        option: ColumnOption::Generated {
            generated_as: GeneratedAs::ByDefault,
            sequence_options: Some(vec![]),
            generation_expr: None,
            generation_expr_mode: None,
            generated_keyword: true,
        },
    }
}

/// The signed type KiteSQL's identity columns require, for MySQL's unsigned integer types.
fn signed(data_type: &DataType) -> Option<DataType> {
    Some(match data_type {
        DataType::TinyIntUnsigned(n) => DataType::TinyInt(*n),
        DataType::SmallIntUnsigned(n) => DataType::SmallInt(*n),
        DataType::Int2Unsigned(n) => DataType::Int2(*n),
        DataType::MediumIntUnsigned(n) => DataType::MediumInt(*n),
        DataType::IntUnsigned(n) => DataType::Int(*n),
        DataType::Int4Unsigned(n) => DataType::Int4(*n),
        DataType::IntegerUnsigned(n) => DataType::Integer(*n),
        DataType::BigIntUnsigned(n) => DataType::BigInt(*n),
        DataType::Int8Unsigned(n) => DataType::Int8(*n),
        _ => return None,
    })
}

/// Rewrites `AUTO_INCREMENT` and `SERIAL` columns of `CREATE TABLE` into an identity column.
pub(crate) fn rewrite_create_table(create: &mut CreateTable) -> Result<(), DatabaseError> {
    let auto_columns = create
        .columns
        .iter()
        .filter(|column| {
            is_serial(&column.data_type)
                || column.options.iter().any(|o| is_auto_increment(&o.option))
        })
        .count();
    if auto_columns == 0 {
        return Ok(());
    }
    if auto_columns > 1 {
        return Err(DatabaseError::InvalidValue(
            ONE_AUTO_COLUMN_AS_KEY.to_string(),
        ));
    }
    take_start(&mut create.table_options)?;
    let constraints = create.constraints.clone();
    for column in create.columns.iter_mut() {
        let serial = is_serial(&column.data_type);
        if !serial && !column.options.iter().any(|o| is_auto_increment(&o.option)) {
            continue;
        }
        column.options.retain(|o| !is_auto_increment(&o.option));
        if serial {
            column.data_type = DataType::BigInt(None);
            column
                .options
                .retain(|o| !matches!(o.option, ColumnOption::Null));
            if !column
                .options
                .iter()
                .any(|o| matches!(o.option, ColumnOption::NotNull))
            {
                column.options.push(ColumnOptionDef {
                    name: None,
                    option: ColumnOption::NotNull,
                });
            }
            if !column
                .options
                .iter()
                .any(|o| matches!(o.option, ColumnOption::Unique(_)))
            {
                column.options.push(ColumnOptionDef {
                    name: None,
                    option: ColumnOption::Unique(UniqueConstraint {
                        name: None,
                        index_name: None,
                        index_type_display: KeyOrIndexDisplay::None,
                        index_type: None,
                        columns: vec![],
                        index_options: vec![],
                        characteristics: None,
                        nulls_distinct: NullsDistinctOption::None,
                    }),
                });
            }
        } else {
            if !is_key(column, &constraints) {
                return Err(DatabaseError::InvalidValue(
                    ONE_AUTO_COLUMN_AS_KEY.to_string(),
                ));
            }
            if column
                .options
                .iter()
                .any(|o| matches!(o.option, ColumnOption::Null))
            {
                return Err(DatabaseError::InvalidValue(
                    NULLABLE_AUTO_COLUMN.to_string(),
                ));
            }
        }
        if let Some(data_type) = signed(&column.data_type) {
            column.data_type = data_type;
        }
        column.options.push(identity());
    }
    Ok(())
}

// GRCOV_EXCL_START
#[cfg(test)]
mod tests {
    use super::rewrite_create_table;
    use sqlparser::ast::Statement;
    use sqlparser::dialect::MySqlDialect;
    use sqlparser::parser::Parser;

    fn rewrite(sql: &str) -> Result<String, String> {
        let mut stmt = Parser::parse_sql(&MySqlDialect {}, sql).unwrap().remove(0);
        let Statement::CreateTable(create) = &mut stmt else {
            unreachable!()
        };
        rewrite_create_table(create).map_err(|e| e.to_string())?;
        Ok(stmt.to_string().trim_end().to_string())
    }

    #[test]
    fn auto_increment_becomes_an_identity_column() {
        assert_eq!(
            rewrite("CREATE TABLE t (id INT AUTO_INCREMENT PRIMARY KEY, v INT) AUTO_INCREMENT = 7")
                .unwrap(),
            "CREATE TABLE t (id INT PRIMARY KEY GENERATED BY DEFAULT AS IDENTITY, v INT)"
        );
        assert_eq!(
            rewrite("CREATE TABLE t (id SERIAL, PRIMARY KEY (id))").unwrap(),
            "CREATE TABLE t (id BIGINT NOT NULL UNIQUE GENERATED BY DEFAULT AS IDENTITY, PRIMARY KEY (id))"
        );
        // KiteSQL's identity columns are signed
        assert_eq!(
            rewrite("CREATE TABLE t (id INT UNSIGNED NOT NULL AUTO_INCREMENT PRIMARY KEY)")
                .unwrap(),
            "CREATE TABLE t (id INT NOT NULL PRIMARY KEY GENERATED BY DEFAULT AS IDENTITY)"
        );
        assert_eq!(
            rewrite("CREATE TABLE t (id BIGINT(20) UNSIGNED AUTO_INCREMENT, UNIQUE KEY (id))")
                .unwrap(),
            "CREATE TABLE t (id BIGINT(20) GENERATED BY DEFAULT AS IDENTITY, UNIQUE KEY (id))"
        );
        assert!(
            rewrite("CREATE TABLE t (k INT PRIMARY KEY, id INT AUTO_INCREMENT)")
                .unwrap_err()
                .contains("only one auto column")
        );
        assert!(rewrite(
            "CREATE TABLE t (id INT AUTO_INCREMENT PRIMARY KEY, j INT AUTO_INCREMENT UNIQUE)"
        )
        .unwrap_err()
        .contains("only one auto column"));
        // no auto column: untouched, including the table option
        assert_eq!(
            rewrite("CREATE TABLE t (id INT PRIMARY KEY) AUTO_INCREMENT = 7").unwrap(),
            "CREATE TABLE t (id INT PRIMARY KEY) AUTO_INCREMENT = 7"
        );
    }
}
// GRCOV_EXCL_STOP
