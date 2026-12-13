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

//! Sqllogictest suites that pass against KipData/KiteSQL main with default features.

use kite_sql::db::{ConsumeMut, DataBaseBuilder, Database, TransactionIter};
use kite_sql::errors::DatabaseError;
use kite_sql::planner::PlanArena;
use kite_sql::storage::lmdb::LmdbStorage;
use kite_sql::types::value::DataValue;
use kite_sql_mysql::{install_mysql_functions, MySqlBuilderExt, MySqlDialect};
use sqllogictest::{DBOutput, DefaultColumnType, Runner};
use std::path::Path;
use tempfile::TempDir;

struct MysqlSlt {
    db: Database<LmdbStorage, MySqlDialect>,
}

impl sqllogictest::DB for MysqlSlt {
    type Error = DatabaseError;
    type ColumnType = DefaultColumnType;

    fn run(&mut self, sql: &str) -> Result<DBOutput<Self::ColumnType>, Self::Error> {
        self.db
            .run_mut(sql, Render(|_, value: &DataValue| value.to_string()))
    }
}

struct Render<F>(F);

impl<F: FnMut(usize, &DataValue) -> String + Send> ConsumeMut<LmdbStorage> for Render<F> {
    type Output = DBOutput<DefaultColumnType>;

    fn consume<'a>(
        mut self,
        iter: &mut TransactionIter<
            'a,
            'a,
            <LmdbStorage as kite_sql::storage::Storage>::TransactionType<'a>,
            PlanArena<'a>,
        >,
    ) -> Result<Self::Output, DatabaseError> {
        let width = iter.schema(|schema| schema.len());
        let types = vec![DefaultColumnType::Any; width];
        let mut rows = Vec::new();
        while let Some(row) = iter.next_tuple(|_, tuple| {
            tuple
                .iter()
                .enumerate()
                .map(|(i, value)| (self.0)(i, value))
                .collect()
        })? {
            rows.push(row);
        }
        if rows.is_empty() {
            Ok(DBOutput::StatementComplete(0))
        } else {
            Ok(DBOutput::Rows { types, rows })
        }
    }
}

fn mysql_db(dir: &Path) -> Result<MysqlSlt, DatabaseError> {
    let storage = LmdbStorage::new(dir)?;
    let mut db = DataBaseBuilder::path(".")
        .with_mysql()
        .build_with_storage(storage)?;
    install_mysql_functions(&mut db)?;
    Ok(MysqlSlt { db })
}

/// Suites exercised on every CI run (default feature set / upstream main).
/// Suites that need gated hooks (collation, identity, numeric typing, upsert, …)
/// stay under `tests/slt_mysql/` but are not listed here until those hooks land.
const DEFAULT_SLT: &[&str] = &[
    "tests/slt_mysql/backticks.slt",
    "tests/slt_mysql/tinyint_1.slt",
    "tests/slt_mysql/text_types.slt",
    "tests/slt_mysql/bit_type.slt",
    "tests/slt_mysql/serial_type.slt",
    "tests/slt_mysql/limit_offset.slt",
    "tests/slt_mysql/like_escape_case.slt",
    "tests/slt_mysql/cast_target_types.slt",
    "tests/slt_mysql/alter_table_add_column.slt",
    "tests/slt_mysql/greatest_least.slt",
    "tests/slt_mysql/auto_increment.slt",
    "tests/slt_mysql/isnull.slt",
    "tests/slt_mysql/round.slt",
];

#[test]
fn default_feature_slt_suites() {
    let temp_dir = TempDir::new().expect("temp dir");
    for path in DEFAULT_SLT {
        let path = Path::new(path);
        assert!(path.exists(), "missing {path:?}");
        let suite_dir = TempDir::new_in(temp_dir.path()).expect("suite dir");
        let mut runner = Runner::new(|| std::future::ready(mysql_db(suite_dir.path())));
        if let Err(err) = runner.run_file(path) {
            panic!("{}: {err}", path.display());
        }
    }
}
