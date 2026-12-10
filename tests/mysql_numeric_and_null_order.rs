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

//! The dialect settings upstream added for MySQL semantics (KipData/KiteSQL#427, #428):
//! NULL order and the types of arithmetic.

use kite_sql::db::{DataBaseBuilder, Database};
use kite_sql::errors::DatabaseError;
use kite_sql::storage::lmdb::LmdbStorage;
use kite_sql::types::value::DataValue;
use kite_sql::types::LogicalType;
use kite_sql_mysql::{MySqlBuilderExt, MySqlDialect};
use tempfile::TempDir;

fn open(dir: &TempDir) -> Result<Database<LmdbStorage, MySqlDialect>, DatabaseError> {
    DataBaseBuilder::path(dir.path()).with_mysql().build_lmdb()
}

fn rows(
    db: &Database<LmdbStorage, MySqlDialect>,
    sql: &str,
) -> Result<(Vec<LogicalType>, Vec<Vec<DataValue>>), DatabaseError> {
    let mut result = db.run(sql)?;
    let types = result.schema(|schema| schema.iter().map(|c| c.datatype().clone()).collect());
    let mut rows = Vec::new();
    while let Some(row) = result.next_tuple(|_, row| row.take_values())? {
        rows.push(row);
    }
    result.done()?;
    Ok((types, rows))
}

fn decimal(text: &str) -> DataValue {
    DataValue::Decimal(text.parse().unwrap())
}

/// The value with its trailing zeros removed, so that equal numbers compare equal.
fn normalized(value: &DataValue) -> DataValue {
    match value {
        DataValue::Decimal(d) => DataValue::Decimal(d.normalize()),
        DataValue::Int32(i) => DataValue::Decimal((*i).into()),
        other => panic!("{other:?}"),
    }
}

#[test]
fn nulls_sort_first_ascending_and_last_descending() -> Result<(), DatabaseError> {
    let dir = TempDir::new().unwrap();
    let mut db = open(&dir)?;
    db.ddl("CREATE TABLE t (id INT PRIMARY KEY, n INT)")?;
    db.run("INSERT INTO t VALUES (1, 2), (2, NULL), (3, 1)")?
        .done()?;
    let ids = |sql: &str| -> Result<Vec<i32>, DatabaseError> {
        Ok(rows(&db, sql)?
            .1
            .into_iter()
            .map(|row| match row[0] {
                DataValue::Int32(id) => id,
                ref other => panic!("{other:?}"),
            })
            .collect())
    };
    assert_eq!(ids("SELECT id FROM t ORDER BY n")?, vec![2, 3, 1]);
    assert_eq!(ids("SELECT id FROM t ORDER BY n DESC")?, vec![1, 3, 2]);
    assert_eq!(
        ids("SELECT id FROM t ORDER BY n NULLS LAST")?,
        vec![3, 1, 2]
    );
    Ok(())
}

#[test]
fn division_of_exact_values_is_a_decimal() -> Result<(), DatabaseError> {
    let dir = TempDir::new().unwrap();
    let db = open(&dir)?;
    let (types, values) = rows(&db, "SELECT 7 / 2, 1 / 3, 10 % 4")?;
    assert!(matches!(types[0], LogicalType::Decimal(..)), "{types:?}");
    // The value is rounded to the scale, not padded to it (`3.50`, MySQL shows `3.5000`).
    assert_eq!(
        values[0].iter().map(normalized).collect::<Vec<_>>(),
        vec![decimal("3.5"), decimal("0.3333"), decimal("2")]
    );
    Ok(())
}

#[test]
fn decimal_arithmetic_keeps_mysql_scales() -> Result<(), DatabaseError> {
    let dir = TempDir::new().unwrap();
    let mut db = open(&dir)?;
    db.ddl("CREATE TABLE t (id INT PRIMARY KEY, d DECIMAL(10,2), e DECIMAL(5,3))")?;
    db.run("INSERT INTO t VALUES (1, 1.25, 2.500)")?.done()?;
    let (types, values) = rows(&db, "SELECT d + e, d * e, d / e, d + 1 FROM t")?;
    assert_eq!(
        types,
        vec![
            LogicalType::Decimal(Some(12), Some(3)),
            LogicalType::Decimal(Some(15), Some(5)),
            LogicalType::Decimal(Some(17), Some(6)),
            LogicalType::Decimal(Some(13), Some(2)),
        ]
    );
    let numbers: Vec<_> = values[0]
        .iter()
        .map(|v| match v {
            DataValue::Decimal(d) => d.normalize(),
            other => panic!("{other:?}"),
        })
        .collect();
    let expected: Vec<rust_decimal::Decimal> = ["3.75", "3.125", "0.5", "2.25"]
        .iter()
        .map(|s| s.parse().unwrap())
        .collect();
    assert_eq!(numbers, expected);
    Ok(())
}

#[test]
fn float_and_integer_arithmetic_keep_engine_types() -> Result<(), DatabaseError> {
    let dir = TempDir::new().unwrap();
    let db = open(&dir)?;
    let (types, values) = rows(&db, "SELECT 1e0 + 1, 2 + 3, 2 * 3")?;
    assert_eq!(types[0], LogicalType::Double);
    assert!(types[1].is_signed_numeric() && types[2].is_signed_numeric());
    assert_eq!(values[0][0], DataValue::Float64(2.0.into()));
    Ok(())
}
