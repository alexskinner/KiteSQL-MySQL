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

//! MySQL statements that the engine now supports itself (KipData/KiteSQL#422, #425, #436,
//! #438), run through the MySQL dialect.

use kite_sql::db::{DataBaseBuilder, Database};
use kite_sql::errors::DatabaseError;
use kite_sql::storage::lmdb::LmdbStorage;
use kite_sql::types::value::DataValue;
use kite_sql_mysql::{MySqlBuilderExt, MySqlDialect};
use tempfile::TempDir;

fn open(dir: &TempDir) -> Result<Database<LmdbStorage, MySqlDialect>, DatabaseError> {
    DataBaseBuilder::path(dir.path()).with_mysql().build_lmdb()
}

fn rows(
    db: &Database<LmdbStorage, MySqlDialect>,
    sql: &str,
) -> Result<Vec<Vec<DataValue>>, DatabaseError> {
    let mut result = db.run(sql)?;
    let mut rows = Vec::new();
    while let Some(row) = result.next_tuple(|_, row| row.take_values())? {
        rows.push(row);
    }
    result.done()?;
    Ok(rows)
}

fn text(value: &str) -> DataValue {
    DataValue::from(value.to_string())
}

#[test]
fn group_concat_order_by_and_separator() -> Result<(), DatabaseError> {
    let dir = TempDir::new().unwrap();
    let mut db = open(&dir)?;
    db.ddl("CREATE TABLE t (id INT PRIMARY KEY, g INT, s VARCHAR(10))")?;
    db.run("INSERT INTO t VALUES (1, 1, 'b'), (2, 1, 'a'), (3, 2, 'c')")?
        .done()?;
    assert_eq!(
        rows(
            &db,
            "SELECT g, GROUP_CONCAT(s ORDER BY s DESC SEPARATOR '-') FROM t GROUP BY g ORDER BY g"
        )?,
        vec![
            vec![DataValue::Int32(1), text("b-a")],
            vec![DataValue::Int32(2), text("c")],
        ]
    );
    Ok(())
}

#[test]
fn joined_update_set_reads_the_joined_table() -> Result<(), DatabaseError> {
    let dir = TempDir::new().unwrap();
    let mut db = open(&dir)?;
    db.ddl("CREATE TABLE a (id INT PRIMARY KEY, v INT)")?;
    db.ddl("CREATE TABLE b (id INT PRIMARY KEY, w INT)")?;
    db.run("INSERT INTO a VALUES (1, 0), (2, 0)")?.done()?;
    db.run("INSERT INTO b VALUES (1, 10)")?.done()?;
    db.run("UPDATE a JOIN b ON a.id = b.id SET v = b.w + 1")?
        .done()?;
    assert_eq!(
        rows(&db, "SELECT id, v FROM a ORDER BY id")?,
        vec![
            vec![DataValue::Int32(1), DataValue::Int32(11)],
            vec![DataValue::Int32(2), DataValue::Int32(0)],
        ]
    );
    Ok(())
}

#[test]
fn group_by_primary_key_determines_the_row() -> Result<(), DatabaseError> {
    let dir = TempDir::new().unwrap();
    let mut db = open(&dir)?;
    db.ddl("CREATE TABLE t (id INT PRIMARY KEY, name VARCHAR(10), n INT)")?;
    db.run("INSERT INTO t VALUES (1, 'x', 5), (2, 'y', 6)")?
        .done()?;
    assert_eq!(
        rows(
            &db,
            "SELECT id, name, SUM(n) FROM t GROUP BY id ORDER BY id"
        )?,
        vec![
            vec![DataValue::Int32(1), text("x"), DataValue::Int32(5)],
            vec![DataValue::Int32(2), text("y"), DataValue::Int32(6)],
        ]
    );
    Ok(())
}

#[test]
fn trim_of_null_is_null() -> Result<(), DatabaseError> {
    let dir = TempDir::new().unwrap();
    let db = open(&dir)?;
    assert_eq!(
        rows(&db, "SELECT TRIM(NULL FROM 'abc'), TRIM('a' FROM 'abca')")?,
        vec![vec![DataValue::Null, text("bc")]]
    );
    Ok(())
}

#[test]
#[ignore = "upstream joined UPDATE does not accept a qualified SET target (a.v = ...)"]
fn joined_update_with_a_qualified_set_target() -> Result<(), DatabaseError> {
    let dir = TempDir::new().unwrap();
    let mut db = open(&dir)?;
    db.ddl("CREATE TABLE a (id INT PRIMARY KEY, v INT)")?;
    db.ddl("CREATE TABLE b (id INT PRIMARY KEY, w INT)")?;
    db.run("INSERT INTO a VALUES (1, 0)")?.done()?;
    db.run("INSERT INTO b VALUES (1, 10)")?.done()?;
    db.run("UPDATE a JOIN b ON a.id = b.id SET a.v = b.w + 1")?
        .done()?;
    assert_eq!(
        rows(&db, "SELECT id, v FROM a")?,
        vec![vec![DataValue::Int32(1), DataValue::Int32(11)]]
    );
    Ok(())
}
