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

//! MySQL AUTO_INCREMENT: the counter persists across a restart. (LAST_INSERT_ID() is the
//! embedding's to provide: the engine does not report generated values.)

use kite_sql::db::{CatalogKind, DataBaseBuilder};
use kite_sql::dialect::SqlDialect;
use kite_sql::errors::DatabaseError;
use kite_sql::storage::Storage;
use kite_sql_mysql::MySqlBuilderExt;
use tempfile::TempDir;

fn ints<S: Storage, D: SqlDialect>(
    database: &kite_sql::db::Database<S, D>,
    sql: &str,
) -> Result<Vec<String>, DatabaseError> {
    let mut result = database.run(sql)?;
    let mut out = Vec::new();
    while let Some(value) = result.next_tuple(|_, row| row[0].to_string())? {
        out.push(value);
    }
    result.done()?;
    Ok(out)
}

#[test]
fn test_auto_increment_counter_survives_restart() -> Result<(), DatabaseError> {
    let temp_dir = TempDir::new().expect("unable to create temporary working directory");
    {
        let mut database = DataBaseBuilder::path(temp_dir.path())
            .with_mysql()
            .build_lmdb()?;
        database.ddl("CREATE TABLE t (id INT AUTO_INCREMENT PRIMARY KEY, v INT)")?;
        database
            .run("INSERT INTO t (v) VALUES (1), (2), (3)")?
            .done()?;
        database.run("DELETE FROM t WHERE id = 3")?.done()?;
    }
    let mut database = DataBaseBuilder::path(temp_dir.path())
        .with_mysql()
        .build_lmdb()?;
    database.load(CatalogKind::Table("t".into()))?;
    // MySQL 8 persists the counter: the deleted 3 is not handed out again.
    database.run("INSERT INTO t (v) VALUES (4)")?.done()?;
    assert_eq!(
        ints(&database, "SELECT id FROM t ORDER BY id")?,
        ["1", "2", "4"]
    );
    Ok(())
}
