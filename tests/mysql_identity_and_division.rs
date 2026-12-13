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

//! AUTO_INCREMENT / SERIAL on the engine's identity columns (KipData/KiteSQL#433) and
//! MySQL's NULL for division by zero, through the MySQL dialect.

use kite_sql::db::{CatalogKind, DataBaseBuilder, Database};
use kite_sql::errors::DatabaseError;
use kite_sql::storage::lmdb::LmdbStorage;
use kite_sql::types::value::DataValue;
use kite_sql_mysql::{install_mysql_functions, MySqlBuilderExt, MySqlDialect};
use tempfile::TempDir;

type MyDb = Database<LmdbStorage, MySqlDialect>;

fn open(dir: &TempDir) -> Result<MyDb, DatabaseError> {
    let storage = LmdbStorage::new(dir.path())?;
    let mut db = DataBaseBuilder::path(".")
        .with_mysql()
        .build_with_storage(storage)?;
    install_mysql_functions(&mut db)?;
    Ok(db)
}

fn rows(db: &MyDb, sql: &str) -> Result<Vec<Vec<DataValue>>, DatabaseError> {
    let mut result = db.run(sql)?;
    let mut rows = Vec::new();
    while let Some(row) = result.next_tuple(|_, row| row.take_values())? {
        rows.push(row);
    }
    result.done()?;
    Ok(rows)
}

fn ids(db: &MyDb, sql: &str) -> Result<Vec<String>, DatabaseError> {
    Ok(rows(db, sql)?
        .into_iter()
        .map(|row| {
            row.iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join(",")
        })
        .collect())
}

fn one(db: &MyDb, sql: &str) -> Result<DataValue, DatabaseError> {
    Ok(rows(db, sql)?.remove(0).remove(0))
}

#[test]
fn auto_increment_generates_and_continues_after_explicit_values() -> Result<(), DatabaseError> {
    let dir = TempDir::new().unwrap();
    let mut db = open(&dir)?;
    db.ddl("CREATE TABLE t (id INT AUTO_INCREMENT PRIMARY KEY, v INT)")?;
    db.run("INSERT INTO t (v) VALUES (10), (20)")?.done()?;
    db.run("INSERT INTO t (id, v) VALUES (10, 30)")?.done()?;
    db.run("INSERT INTO t (v) VALUES (40)")?.done()?;
    assert_eq!(
        ids(&db, "SELECT id, v FROM t ORDER BY id")?,
        ["1,10", "2,20", "10,30", "11,40"]
    );
    Ok(())
}

#[test]
fn auto_increment_zero_and_null_generate_the_next_value() -> Result<(), DatabaseError> {
    let dir = TempDir::new().unwrap();
    let mut db = open(&dir)?;
    db.ddl("CREATE TABLE t (id INT AUTO_INCREMENT PRIMARY KEY, v INT)")?;
    db.run("INSERT INTO t (id, v) VALUES (0, 1), (NULL, 2), (0, 3)")?
        .done()?;
    assert_eq!(
        ids(&db, "SELECT id, v FROM t ORDER BY id")?,
        ["1,1", "2,2", "3,3"]
    );
    Ok(())
}

#[test]
fn auto_increment_does_not_reuse_deleted_values_and_survives_reopen() -> Result<(), DatabaseError> {
    let dir = TempDir::new().unwrap();
    {
        let mut db = open(&dir)?;
        db.ddl("CREATE TABLE t (id BIGINT AUTO_INCREMENT PRIMARY KEY, v INT)")?;
        db.run("INSERT INTO t (v) VALUES (1), (2), (3)")?.done()?;
        db.run("DELETE FROM t WHERE id = 3")?.done()?;
    }
    let mut db = open(&dir)?;
    db.load(CatalogKind::Table("t".into()))?;
    db.run("INSERT INTO t (v) VALUES (4)")?.done()?;
    assert_eq!(
        ids(&db, "SELECT id, v FROM t ORDER BY id")?,
        ["1,1", "2,2", "4,4"]
    );
    Ok(())
}

#[test]
fn serial_and_unsigned_auto_increment_columns_are_identity_columns() -> Result<(), DatabaseError> {
    let dir = TempDir::new().unwrap();
    let mut db = open(&dir)?;
    db.ddl("CREATE TABLE s (id SERIAL, v INT, PRIMARY KEY (id))")?;
    db.ddl("CREATE TABLE u (id INT UNSIGNED AUTO_INCREMENT, v INT, PRIMARY KEY (id))")?;
    db.ddl("CREATE TABLE o (id INT AUTO_INCREMENT, v INT, PRIMARY KEY (id)) AUTO_INCREMENT=100")?;
    for table in ["s", "u", "o"] {
        db.run(format!("INSERT INTO {table} (v) VALUES (7), (8)"))?
            .done()?;
    }
    assert_eq!(ids(&db, "SELECT id, v FROM s ORDER BY id")?, ["1,7", "2,8"]);
    assert_eq!(ids(&db, "SELECT id, v FROM u ORDER BY id")?, ["1,7", "2,8"]);
    // the table option parses; the engine has no start value, the counter starts at 1
    assert_eq!(ids(&db, "SELECT id, v FROM o ORDER BY id")?, ["1,7", "2,8"]);
    Ok(())
}

#[test]
fn auto_increment_must_be_a_key() -> Result<(), DatabaseError> {
    let dir = TempDir::new().unwrap();
    let mut db = open(&dir)?;
    assert!(db
        .ddl("CREATE TABLE t (k INT PRIMARY KEY, id INT AUTO_INCREMENT)")
        .is_err());
    assert!(db
        .ddl("CREATE TABLE t (id INT AUTO_INCREMENT PRIMARY KEY, id2 INT AUTO_INCREMENT UNIQUE)")
        .is_err());
    Ok(())
}

#[test]
fn division_by_zero_is_null() -> Result<(), DatabaseError> {
    let dir = TempDir::new().unwrap();
    let mut db = open(&dir)?;
    for sql in [
        "SELECT 1 / 0",
        "SELECT 1.5 / 0",
        "SELECT 1 / 0.0",
        "SELECT 0 / 0",
        "SELECT 1 / (2 - 2)",
        "SELECT 1 / (2 / 0)",
        "SELECT 1 % 0",
        "SELECT MOD(1, 0)",
        "SELECT 1 DIV 0",
        "SELECT 1 / NULL",
    ] {
        assert_eq!(one(&db, sql)?, DataValue::Null, "{sql}");
    }
    db.ddl("CREATE TABLE t (id INT PRIMARY KEY, a INT, b INT)")?;
    db.run("INSERT INTO t VALUES (1, 6, 3), (2, 6, 0), (3, 6, NULL)")?
        .done()?;
    assert_eq!(
        ids(&db, "SELECT id, a / b FROM t ORDER BY id")?,
        ["1,2.0000", "2,NULL", "3,NULL"]
    );
    assert_eq!(
        ids(&db, "SELECT id FROM t WHERE a / b IS NULL ORDER BY id")?,
        ["2", "3"]
    );
    db.run("UPDATE t SET a = a / b WHERE id = 2")?.done()?;
    assert_eq!(one(&db, "SELECT a FROM t WHERE id = 2")?, DataValue::Null);
    Ok(())
}

#[test]
fn division_keeps_mysql_results_for_nonzero_divisors() -> Result<(), DatabaseError> {
    let dir = TempDir::new().unwrap();
    let db = open(&dir)?;
    assert_eq!(one(&db, "SELECT 10 / 4")?.to_string(), "2.5000");
    assert_eq!(one(&db, "SELECT 10 DIV 4")?.to_string(), "2");
    assert_eq!(one(&db, "SELECT -7 / 2")?.to_string(), "-3.5000");
    assert_eq!(one(&db, "SELECT 1 / 3")?.to_string(), "0.3333");
    Ok(())
}

#[test]
fn other_dialects_still_reject_division_by_zero() -> Result<(), DatabaseError> {
    let dir = TempDir::new().unwrap();
    let db = DataBaseBuilder::path(dir.path()).build_lmdb()?;
    let outcome = db.run("SELECT 1 / 0").and_then(|mut result| {
        while result.next_tuple(|_, _| ())?.is_some() {}
        result.done()
    });
    assert!(outcome.is_err());
    Ok(())
}
