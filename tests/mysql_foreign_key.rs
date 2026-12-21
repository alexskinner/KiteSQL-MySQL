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

//! MySQL foreign keys create the child index (KipData/KiteSQL#454) through
//! `SqlDialect::foreign_key_creates_index`.

use kite_sql::db::{DataBaseBuilder, Database};
use kite_sql::errors::DatabaseError;
use kite_sql::storage::lmdb::LmdbStorage;
use kite_sql_mysql::{MySqlBuilderExt, MySqlDialect};
use tempfile::TempDir;

type MyDb = Database<LmdbStorage, MySqlDialect>;

fn open(dir: &TempDir) -> Result<MyDb, DatabaseError> {
    DataBaseBuilder::path(dir.path()).with_mysql().build_lmdb()
}

fn needs_it(result: Result<(), DatabaseError>, foreign_key: &str) {
    let error = result.unwrap_err().to_string();
    assert!(
        error.contains(&format!("foreign key `{foreign_key}` needs it")),
        "{error}"
    );
}

#[test]
fn foreign_key_creates_the_child_index() -> Result<(), DatabaseError> {
    let dir = TempDir::new().unwrap();
    let mut db = open(&dir)?;

    db.ddl("CREATE TABLE p (id INT PRIMARY KEY)")?;
    db.run("INSERT INTO p VALUES (1), (2), (3)")?.done()?;

    // Without an index led by its columns, the foreign key creates `{columns}_index`, or the
    // index named in FOREIGN KEY.
    db.ddl("CREATE TABLE c (id INT PRIMARY KEY, pid INT REFERENCES p(id))")?;
    db.ddl(
        "CREATE TABLE c_named (id INT PRIMARY KEY, pid INT, \
         FOREIGN KEY fk_idx (pid) REFERENCES p(id))",
    )?;
    needs_it(db.ddl("DROP INDEX c.pid_index"), "c_fk_1");
    // Rows inserted later are written to it, so a parent delete finds them.
    db.run("INSERT INTO c VALUES (1, 3)")?.done()?;
    assert!(matches!(
        db.run("DELETE FROM p WHERE id = 3")?.done(),
        Err(DatabaseError::ForeignKeyViolation(name)) if name == "c_fk_1"
    ));
    needs_it(db.ddl("DROP INDEX c_named.fk_idx"), "c_named_fk_1");

    // An index that is already there is used, and the index name is ignored.
    db.ddl(
        "CREATE TABLE c_own (id INT PRIMARY KEY, pid INT, INDEX own (pid), \
         FOREIGN KEY unused (pid) REFERENCES p(id))",
    )?;
    needs_it(db.ddl("DROP INDEX c_own.own"), "c_own_fk_1");
    assert!(db.ddl("DROP INDEX c_own.unused").is_err());

    // ALTER TABLE fills the created index with the rows already in the table, which a
    // parent delete then finds.
    db.ddl("CREATE TABLE c_alter (id INT PRIMARY KEY, pid INT)")?;
    db.run("INSERT INTO c_alter VALUES (1, 1), (2, NULL)")?
        .done()?;
    db.ddl("ALTER TABLE c_alter ADD FOREIGN KEY (pid) REFERENCES p(id)")?;
    assert!(matches!(
        db.run("DELETE FROM p WHERE id = 1")?.done(),
        Err(DatabaseError::ForeignKeyViolation(name)) if name == "c_alter_fk_1"
    ));
    db.run("DELETE FROM p WHERE id = 2")?.done()?;

    // The index stays after the foreign key is dropped.
    db.ddl("ALTER TABLE c_alter DROP CONSTRAINT c_alter_fk_1")?;
    db.ddl("DROP INDEX c_alter.pid_index")?;

    // A foreign key on two columns creates a composite index.
    db.ddl("CREATE TABLE p_pair (a INT, b INT, PRIMARY KEY (a, b))")?;
    db.ddl("CREATE TABLE c_pair (id INT PRIMARY KEY, a INT, b INT)")?;
    db.ddl("ALTER TABLE c_pair ADD FOREIGN KEY (a, b) REFERENCES p_pair(a, b)")?;
    needs_it(db.ddl("DROP INDEX c_pair.a_b_index"), "c_pair_fk_1");
    Ok(())
}

#[test]
fn foreign_key_enforces_parent_and_cascades_delete() -> Result<(), DatabaseError> {
    let dir = TempDir::new().unwrap();
    let mut db = open(&dir)?;

    db.ddl("CREATE TABLE parent (id INT PRIMARY KEY)")?;
    db.ddl(
        "CREATE TABLE child (
            id INT PRIMARY KEY,
            parent_id INT,
            FOREIGN KEY (parent_id) REFERENCES parent(id) ON DELETE CASCADE
        )",
    )?;
    db.run("INSERT INTO parent VALUES (1), (2)")?.done()?;
    db.run("INSERT INTO child VALUES (10, 1), (20, 2)")?
        .done()?;

    assert!(db.run("INSERT INTO child VALUES (30, 3)")?.done().is_err());

    db.run("DELETE FROM parent WHERE id = 1")?.done()?;
    let mut result = db.run("SELECT id FROM child ORDER BY id")?;
    let mut ids = Vec::new();
    while let Some(id) = result.next_tuple(|_, row| row.take_values())? {
        ids.push(id);
    }
    result.done()?;
    assert_eq!(
        ids,
        vec![vec![kite_sql::types::value::DataValue::Int32(20)]]
    );
    Ok(())
}
