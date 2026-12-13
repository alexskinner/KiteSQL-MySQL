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

//! A user-defined aggregate (KipData/KiteSQL#437) registered on a database that uses the MySQL
//! dialect. `BIT_OR` is a MySQL aggregate the engine does not have; the fixture below is what a
//! consumer of this crate would register, and it checks the dialect and the new binding path
//! work together without changing the built-in aggregates.

use kite_sql::db::{CatalogKind, DataBaseBuilder, Database};
use kite_sql::errors::DatabaseError;
use kite_sql::expression::function::aggregate::{AggFunctionImpl, AggregateArgs, AggregateState};
use kite_sql::expression::function::FunctionSummary;
use kite_sql::storage::lmdb::LmdbStorage;
use kite_sql::types::value::DataValue;
use kite_sql::types::LogicalType;
use kite_sql_mysql::{MySqlBuilderExt, MySqlDialect};
use std::sync::Arc;
use tempfile::TempDir;

#[derive(Debug)]
struct BitOr(FunctionSummary, LogicalType);

struct BitOrState(i64);

impl AggFunctionImpl for BitOr {
    fn summary(&self) -> &FunctionSummary {
        &self.0
    }

    fn return_type(&self) -> &LogicalType {
        &self.1
    }

    fn accumulator(&self, _constants: &[DataValue]) -> Box<dyn AggregateState> {
        Box::new(BitOrState(0))
    }
}

impl AggregateState for BitOrState {
    fn update(&mut self, args: AggregateArgs<'_>) -> Result<(), DatabaseError> {
        if let Some(value) = args.get(0)?.i64() {
            self.0 |= value;
        }
        Ok(())
    }

    fn evaluate(&self) -> Result<DataValue, DatabaseError> {
        Ok(DataValue::Int64(self.0))
    }

    fn reset(&mut self) {
        self.0 = 0;
    }
}

fn open(dir: &TempDir) -> Result<Database<LmdbStorage, MySqlDialect>, DatabaseError> {
    let mut db = DataBaseBuilder::path(dir.path())
        .with_mysql()
        .build_lmdb()?;
    let summary = FunctionSummary {
        name: "bit_or".into(),
        arg_types: vec![LogicalType::Bigint],
        variadic: false,
    };
    db.load(CatalogKind::AggFunction(Arc::new(BitOr(
        summary,
        LogicalType::Bigint,
    ))))?;
    Ok(db)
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

#[test]
fn user_defined_aggregate_runs_under_the_mysql_dialect() -> Result<(), DatabaseError> {
    let dir = TempDir::new().unwrap();
    let mut db = open(&dir)?;
    db.ddl("CREATE TABLE t (id INT PRIMARY KEY, g INT, flags INT)")?;
    db.run("INSERT INTO t VALUES (1, 1, 1), (2, 1, 4), (3, 2, NULL), (4, 2, 2)")?
        .done()?;
    assert_eq!(
        rows(
            &db,
            "SELECT g, BIT_OR(flags), SUM(flags) FROM t GROUP BY g ORDER BY g"
        )?,
        vec![
            vec![
                DataValue::Int32(1),
                DataValue::Int64(5),
                DataValue::Int32(5)
            ],
            vec![
                DataValue::Int32(2),
                DataValue::Int64(2),
                DataValue::Int32(2)
            ],
        ]
    );
    // No rows: the state's initial value, with the built-in aggregates unchanged next to it.
    assert_eq!(
        rows(&db, "SELECT BIT_OR(flags), COUNT(*) FROM t WHERE id > 100")?,
        vec![vec![DataValue::Int64(0), DataValue::Int64(0)]]
    );
    Ok(())
}
