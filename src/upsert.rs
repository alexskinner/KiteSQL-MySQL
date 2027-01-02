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

//! Lower MySQL `INSERT ... ON DUPLICATE KEY UPDATE` to kite_sql's
//! `INSERT ... ON CONFLICT DO UPDATE` (empty conflict target).
//!
//! Requires the kite_sql upsert branch (`feat/upsert-on-conflict`); see README.

use kite_sql::errors::DatabaseError;
use sqlparser::ast::{
    visit_expressions_mut, Assignment, AssignmentTarget, DoUpdate, Expr, Function, FunctionArg,
    FunctionArgExpr, FunctionArguments, Ident, InsertAliases, ObjectName, ObjectNamePart,
    OnConflict, OnConflictAction, OnInsert, Statement, Value,
};
use std::ops::ControlFlow;

/// Rewrites `ON DUPLICATE KEY UPDATE` on an `INSERT` into `ON CONFLICT DO UPDATE`.
///
/// - `VALUES(col)` and the MySQL 8 insert row alias become `EXCLUDED.col`
/// - Empty conflict target (any primary / unique key), matching MySQL
/// - Insert row-alias column lists (`AS n (a, b, c)`) are rejected
/// - SET assignments that read a column assigned earlier in the same clause are
///   rejected: MySQL evaluates left-to-right; kite_sql evaluates every
///   assignment against the original existing + proposed rows
pub fn rewrite_on_duplicate_key_update(stmt: &mut Statement) -> Result<(), DatabaseError> {
    let Statement::Insert(insert) = stmt else {
        return Ok(());
    };
    let Some(OnInsert::DuplicateKeyUpdate(_)) = insert.on.as_ref() else {
        return Ok(());
    };
    let Some(OnInsert::DuplicateKeyUpdate(mut assignments)) = insert.on.take() else {
        unreachable!("checked as DuplicateKeyUpdate");
    };

    if assignments.is_empty() {
        return Err(DatabaseError::UnsupportedStmt(
            "INSERT ON DUPLICATE KEY UPDATE requires at least one assignment".to_string(),
        ));
    }

    let row_alias = match insert.insert_alias.take() {
        None => None,
        Some(InsertAliases {
            row_alias,
            col_aliases,
        }) => match col_aliases {
            None => Some(row_alias_ident(&row_alias)?),
            Some(cols) if cols.is_empty() => Some(row_alias_ident(&row_alias)?),
            Some(_) => {
                return Err(DatabaseError::UnsupportedStmt(
                    "INSERT ... AS alias (columns) is not supported with ON DUPLICATE KEY UPDATE"
                        .to_string(),
                ));
            }
        },
    };

    reject_left_to_right_dependence(&assignments)?;

    for assignment in &mut assignments {
        let AssignmentTarget::ColumnName(name) = &assignment.target else {
            return Err(DatabaseError::UnsupportedStmt(
                "tuple assignment in ON DUPLICATE KEY UPDATE is not supported".to_string(),
            ));
        };
        if name.0.len() != 1 {
            return Err(DatabaseError::UnsupportedStmt(
                "qualified SET targets in ON DUPLICATE KEY UPDATE are not supported".to_string(),
            ));
        }
        rewrite_proposed_refs(&mut assignment.value, row_alias.as_deref())?;
    }

    insert.on = Some(OnInsert::OnConflict(OnConflict {
        conflict_target: None,
        action: OnConflictAction::DoUpdate(DoUpdate {
            assignments,
            selection: None,
        }),
    }));
    Ok(())
}

fn row_alias_ident(name: &ObjectName) -> Result<String, DatabaseError> {
    match name.0.as_slice() {
        [ObjectNamePart::Identifier(ident)] => Ok(ident.value.clone()),
        _ => Err(DatabaseError::UnsupportedStmt(
            "unsupported INSERT row alias with ON DUPLICATE KEY UPDATE".to_string(),
        )),
    }
}

fn assignment_column(target: &AssignmentTarget) -> Result<&str, DatabaseError> {
    match target {
        AssignmentTarget::ColumnName(name) => match name.0.as_slice() {
            [ObjectNamePart::Identifier(ident)] => Ok(ident.value.as_str()),
            _ => Err(DatabaseError::UnsupportedStmt(
                "qualified SET targets in ON DUPLICATE KEY UPDATE are not supported".to_string(),
            )),
        },
        AssignmentTarget::Tuple(_) => Err(DatabaseError::UnsupportedStmt(
            "tuple assignment in ON DUPLICATE KEY UPDATE is not supported".to_string(),
        )),
    }
}

/// MySQL applies SET assignments left-to-right so a later expression can read a
/// column written earlier in the same clause. kite_sql evaluates every
/// assignment against the original existing row (plus `EXCLUDED`), so those
/// chains would silently disagree; refuse them.
fn reject_left_to_right_dependence(assignments: &[Assignment]) -> Result<(), DatabaseError> {
    let mut assigned: Vec<String> = Vec::with_capacity(assignments.len());
    for assignment in assignments {
        let target = assignment_column(&assignment.target)?.to_ascii_lowercase();
        if let Some(prior) = reads_prior_assignment(&assignment.value, &assigned) {
            return Err(DatabaseError::UnsupportedStmt(format!(
                "ON DUPLICATE KEY UPDATE assignment to `{target}` reads `{prior}` after it was assigned earlier in the same SET clause; MySQL evaluates left-to-right, which kite_sql does not"
            )));
        }
        assigned.push(target);
    }
    Ok(())
}

/// Unqualified identifiers that name a prior SET target. `VALUES(...)` and
/// compound identifiers (row alias / `EXCLUDED`) are blanked first so their
/// column names are not mistaken for existing-row reads.
fn reads_prior_assignment(expr: &Expr, assigned: &[String]) -> Option<String> {
    if assigned.is_empty() {
        return None;
    }
    let mut scrubbed = expr.clone();
    let _ = visit_expressions_mut(&mut scrubbed, |expr| {
        match expr {
            Expr::Function(function) if is_values_function(function) => {
                *expr = Expr::value(Value::Null);
            }
            Expr::CompoundIdentifier(_) => {
                *expr = Expr::value(Value::Null);
            }
            _ => {}
        }
        ControlFlow::<()>::Continue(())
    });
    let mut found = None;
    let _ = visit_expressions_mut(&mut scrubbed, |expr| {
        if let Expr::Identifier(ident) = expr {
            if let Some(name) = assigned
                .iter()
                .find(|name| ident.value.eq_ignore_ascii_case(name))
            {
                found = Some(name.clone());
                return ControlFlow::Break(());
            }
        }
        ControlFlow::Continue(())
    });
    found
}

fn rewrite_proposed_refs(expr: &mut Expr, row_alias: Option<&str>) -> Result<(), DatabaseError> {
    let mut err = None;
    let _ = visit_expressions_mut(expr, |expr| {
        if let Err(e) = rewrite_proposed_ref_node(expr, row_alias) {
            err = Some(e);
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    });
    match err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

fn rewrite_proposed_ref_node(
    expr: &mut Expr,
    row_alias: Option<&str>,
) -> Result<(), DatabaseError> {
    match expr {
        Expr::Function(function) if is_values_function(function) => {
            let col = values_column_arg(function)?;
            *expr = Expr::CompoundIdentifier(vec![Ident::new("EXCLUDED"), col]);
        }
        Expr::CompoundIdentifier(parts) if parts.len() == 2 => {
            if let Some(alias) = row_alias {
                if parts[0].value.eq_ignore_ascii_case(alias) {
                    parts[0] = Ident::new("EXCLUDED");
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn is_values_function(function: &Function) -> bool {
    function.name.0.len() == 1
        && matches!(
            &function.name.0[0],
            ObjectNamePart::Identifier(id) if id.value.eq_ignore_ascii_case("values")
        )
        && function.filter.is_none()
        && function.over.is_none()
        && matches!(function.parameters, FunctionArguments::None)
}

fn values_column_arg(function: &Function) -> Result<Ident, DatabaseError> {
    let FunctionArguments::List(list) = &function.args else {
        return Err(DatabaseError::UnsupportedStmt(
            "VALUES() in ON DUPLICATE KEY UPDATE requires a column name".to_string(),
        ));
    };
    if list.args.len() != 1 || list.duplicate_treatment.is_some() || !list.clauses.is_empty() {
        return Err(DatabaseError::UnsupportedStmt(
            "VALUES() in ON DUPLICATE KEY UPDATE requires a single column name".to_string(),
        ));
    }
    match &list.args[0] {
        FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Identifier(ident))) => Ok(ident.clone()),
        _ => Err(DatabaseError::UnsupportedStmt(
            "VALUES() in ON DUPLICATE KEY UPDATE requires a column name".to_string(),
        )),
    }
}

#[cfg(all(test, feature = "hook-upsert"))]
mod tests {
    use super::*;
    use sqlparser::dialect::MySqlDialect;
    use sqlparser::parser::Parser;

    fn rewrite(sql: &str) -> Result<String, DatabaseError> {
        let mut statements = Parser::new(&MySqlDialect {})
            .try_with_sql(sql)
            .unwrap()
            .parse_statements()
            .unwrap();
        rewrite_on_duplicate_key_update(&mut statements[0])?;
        Ok(statements[0].to_string())
    }

    #[test]
    fn lowers_values_and_row_alias_to_excluded() {
        assert_eq!(
            rewrite(
                "INSERT INTO t VALUES (1, 'Bob', 20) ON DUPLICATE KEY UPDATE name = VALUES(name), counter = VALUES(counter)"
            )
            .unwrap(),
            "INSERT INTO t VALUES (1, 'Bob', 20) ON CONFLICT DO UPDATE SET name = EXCLUDED.name, counter = EXCLUDED.counter"
        );
        assert_eq!(
            rewrite("INSERT INTO t VALUES (1, 7, 0) AS new ON DUPLICATE KEY UPDATE v = new.v")
                .unwrap(),
            "INSERT INTO t VALUES (1, 7, 0) ON CONFLICT DO UPDATE SET v = EXCLUDED.v"
        );
        assert_eq!(
            rewrite(
                "INSERT INTO t VALUES (1, 8, 0) AS New ON DUPLICATE KEY UPDATE v = NEW.v + values(V)"
            )
            .unwrap(),
            "INSERT INTO t VALUES (1, 8, 0) ON CONFLICT DO UPDATE SET v = EXCLUDED.v + EXCLUDED.V"
        );
    }

    #[test]
    fn rejects_column_aliases_and_left_to_right_chains() {
        let err = rewrite(
            "INSERT INTO t VALUES (1, 1, 1) AS n (a, b, c) ON DUPLICATE KEY UPDATE v = n.b",
        )
        .unwrap_err();
        assert!(err.to_string().contains("AS alias (columns)"), "{err}");

        let err =
            rewrite("INSERT INTO t VALUES (1, 2) ON DUPLICATE KEY UPDATE a = VALUES(a), b = a")
                .unwrap_err();
        assert!(
            err.to_string().contains("left-to-right")
                || err.to_string().contains("assigned earlier"),
            "{err}"
        );
    }

    #[test]
    fn allows_reading_existing_row_and_values_together() {
        assert!(rewrite(
            "INSERT INTO t VALUES (1, 3, 0) ON DUPLICATE KEY UPDATE v = v + VALUES(v), c = c + 1"
        )
        .is_ok());
    }
}
