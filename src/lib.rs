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

#![doc = include_str!("../README.md")]

//! # Quick Example
//!
//! ```rust
//! use kite_sql::db::DataBaseBuilder;
//! use kite_sql_mysql::{install_mysql_functions, MySqlBuilderExt};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let mut database = DataBaseBuilder::path(".")
//!     .with_mysql()
//!     .build_in_memory()?;
//! install_mysql_functions(&mut database)?;
//!
//! // Use MySQL-specific types
//! database.ddl("CREATE TABLE test (id INT PRIMARY KEY, bio MEDIUMTEXT)")?;
//! database.run("INSERT INTO test VALUES (1, 'text')")?.done()?;
//!
//! let mut result = database.run("SELECT * FROM test WHERE id = 1")?;
//! let tuple = result.next_tuple(|_, t| t.clone())?.expect("row");
//! result.done()?;
//! # Ok(())
//! # }
//! ```

pub mod auto_increment;
pub mod collation;
pub mod functions;
mod truthiness;
#[cfg(feature = "hook-upsert")]
mod upsert;
pub use functions::MySqlFunctions;

use kite_sql::dialect::{ComputeTypes, SqlDialect};
use kite_sql::errors::DatabaseError;
use kite_sql::expression::agg::AggKind;
use kite_sql::expression::BinaryOperator;
use kite_sql::parser::generic::SqlParser;
use kite_sql::parser::DataTypeMapper;
use kite_sql::types::value::DataValue;
use kite_sql::types::visitor::TypeDisplayVisitor;
use kite_sql::types::{CharLengthUnits, LogicalType};
use sqlparser::ast::{
    visit_expressions_mut, BinaryOperator as SqlBinaryOperator, CastKind, ColumnOption,
    ColumnOptionDef, CreateTableOptions, DataType, ExactNumberInfo, Expr, FunctionArg,
    FunctionArgExpr, FunctionArguments, ObjectName, ObjectNamePart, OrderByKind, Query, SqlOption,
    Statement, Value, VisitMut, VisitorMut,
};
use sqlparser::dialect::MySqlDialect as SqlParserMySqlDialect;
use sqlparser::parser::Parser;
use std::fmt::Debug;
use std::ops::ControlFlow;

pub const DIALECT_MYSQL: &str = "mysql";

/// MySQL's default `div_precision_increment`: the scale digits `/` and AVG add.
const DIV_PRECISION_INCREMENT: u8 = 4;
/// MySQL's largest DECIMAL precision and scale.
const DECIMAL_MAX_PRECISION: u8 = 65;
const DECIMAL_MAX_SCALE: u8 = 30;

/// `AVG(arg)`'s MySQL type: DECIMAL(p + 4, s + 4) for an exact-value argument of precision
/// p and scale s, at most DECIMAL(65,30) (an integer has scale 0 and its type's digit count
/// as precision; a DECIMAL without a declared scale has scale 0, as in MySQL); `None` (DOUBLE)
/// for anything else.
fn mysql_avg_type(arg: &LogicalType) -> Option<LogicalType> {
    let (precision, scale) = match arg {
        // BOOLEAN is TINYINT(1) in MySQL: AVG(b) is DECIMAL(7,4).
        LogicalType::Boolean | LogicalType::Tinyint | LogicalType::UTinyint => (3, 0),
        LogicalType::Smallint | LogicalType::USmallint => (5, 0),
        LogicalType::Integer | LogicalType::UInteger => (10, 0),
        LogicalType::Bigint => (19, 0),
        LogicalType::UBigint => (20, 0),
        LogicalType::Decimal(precision, scale) => {
            let scale = scale.unwrap_or(0);
            (precision.unwrap_or(10).max(scale), scale)
        }
        _ => return None,
    };
    Some(LogicalType::Decimal(
        Some((precision + DIV_PRECISION_INCREMENT).min(DECIMAL_MAX_PRECISION)),
        Some((scale + DIV_PRECISION_INCREMENT).min(DECIMAL_MAX_SCALE)),
    ))
}

/// Precision and scale of an exact-value (integer or DECIMAL) type as MySQL counts them:
/// an integer has scale 0 and its type's digit count as precision (BOOLEAN is TINYINT(1));
/// a DECIMAL keeps its declared precision and scale, precision `None` when undeclared.
/// `None` for FLOAT, DOUBLE, strings and the rest, and for a DECIMAL without a declared
/// scale, whose values carry their own scale.
fn exact_digits(ty: &LogicalType) -> Option<(Option<u8>, u8)> {
    Some(match ty {
        LogicalType::Boolean | LogicalType::Tinyint | LogicalType::UTinyint => (Some(3), 0),
        LogicalType::Smallint | LogicalType::USmallint => (Some(5), 0),
        LogicalType::Integer | LogicalType::UInteger => (Some(10), 0),
        LogicalType::Bigint => (Some(19), 0),
        LogicalType::UBigint => (Some(20), 0),
        LogicalType::Decimal(precision, Some(scale)) => (precision.map(|p| p.max(*scale)), *scale),
        _ => return None,
    })
}

/// MySQL's result type for `left <op> right` on exact values: DECIMAL as soon as one
/// operand is DECIMAL, and always for `/`. Scale: `+ - %` the larger operand scale, `*` the
/// sum of the scales, `/` the dividend's scale plus `div_precision_increment` (4); at most
/// DECIMAL(65,30). Integer `+ - * %` keep the engine's integer types, and an operand that is
/// FLOAT, DOUBLE or a string keeps the engine's (DOUBLE) arithmetic. A DECIMAL operand
/// without a declared scale gives DECIMAL without scale (each value keeps the scale the
/// operation gives it).
fn mysql_arithmetic_type(
    op: &BinaryOperator,
    left: &LogicalType,
    right: &LogicalType,
) -> Option<LogicalType> {
    let is_decimal = |ty: &LogicalType| matches!(ty, LogicalType::Decimal(..));
    let is_exact = |ty: &LogicalType| {
        is_decimal(ty)
            || ty.is_signed_numeric()
            || ty.is_unsigned_numeric()
            || matches!(ty, LogicalType::Boolean)
    };
    if !is_exact(left) || !is_exact(right) {
        return None;
    }
    if !matches!(op, BinaryOperator::Divide) && !is_decimal(left) && !is_decimal(right) {
        return None;
    }
    let (Some((p1, s1)), Some((p2, s2))) = (exact_digits(left), exact_digits(right)) else {
        return Some(LogicalType::Decimal(None, None));
    };
    let (precision, scale) = match op {
        BinaryOperator::Plus | BinaryOperator::Minus => {
            let scale = s1.max(s2);
            let precision = p1
                .zip(p2)
                .map(|(p1, p2)| (p1 - s1).max(p2 - s2) as u16 + scale as u16 + 1);
            (precision, scale as u16)
        }
        BinaryOperator::Multiply => (
            p1.zip(p2).map(|(p1, p2)| p1 as u16 + p2 as u16),
            s1 as u16 + s2 as u16,
        ),
        BinaryOperator::Divide => (
            p1.map(|p1| p1 as u16 + s2 as u16 + DIV_PRECISION_INCREMENT as u16),
            s1 as u16 + DIV_PRECISION_INCREMENT as u16,
        ),
        BinaryOperator::Modulo => (
            p1.zip(p2).map(|(p1, p2)| p1.max(p2) as u16),
            s1.max(s2) as u16,
        ),
        _ => return None,
    };
    let scale = scale.min(DECIMAL_MAX_SCALE as u16) as u8;
    Some(LogicalType::Decimal(
        precision.map(|p| (p.min(DECIMAL_MAX_PRECISION as u16) as u8).max(scale)),
        Some(scale),
    ))
}

/// Largest number of significant digits a DECIMAL value holds here (rust_decimal's 96-bit
/// mantissa); MySQL's DECIMAL goes to 65.
const DECIMAL_VALUE_DIGITS: usize = 28;

/// A MySQL numeric literal: with a decimal point and no exponent it is an exact DECIMAL whose
/// precision and scale are its digits (`0.1`, `00012.340` is DECIMAL(5,3) 12.340); an integer
/// beyond BIGINT is BIGINT UNSIGNED up to 18446744073709551615 and DECIMAL above that.
/// Exponent literals (`1e2`) stay DOUBLE, as do numbers with more digits than a DECIMAL value
/// holds here. `None` leaves the literal to the engine.
fn mysql_number_literal(text: &str) -> Option<Result<DataValue, DatabaseError>> {
    mysql_number_literal_typed(text).map(|r| r.map(|(value, _)| value))
}

/// [`mysql_number_literal`] with the DECIMAL precision and scale MySQL gives the literal.
fn mysql_number_literal_typed(
    text: &str,
) -> Option<Result<(DataValue, LogicalType), DatabaseError>> {
    use std::str::FromStr;

    if text.contains(['e', 'E']) {
        return None;
    }
    let digits = text.trim_start_matches(['-', '+']);
    let (int_part, frac_part) = match digits.split_once('.') {
        Some((int_part, frac_part)) => (int_part, Some(frac_part)),
        None => (digits, None),
    };
    let int_digits = int_part.trim_start_matches('0').len();
    let scale = frac_part.map_or(0, str::len);
    if frac_part.is_none() {
        if text.parse::<i64>().is_ok() {
            return None;
        }
        if let Ok(value) = text.parse::<u64>() {
            return Some(Ok((DataValue::UInt64(value), LogicalType::UBigint)));
        }
    }
    if int_digits + scale > DECIMAL_VALUE_DIGITS {
        return None;
    }
    let normalized = format!(
        "{}{}.{}",
        if text.starts_with('-') { "-" } else { "" },
        if int_part.is_empty() { "0" } else { int_part },
        frac_part.unwrap_or("")
    );
    let normalized = normalized.trim_end_matches('.');
    let value = rust_decimal::Decimal::from_str(normalized).ok()?;
    let precision = (int_digits + scale).max(1) as u8;
    Some(Ok((
        DataValue::Decimal(value),
        LogicalType::Decimal(Some(precision), Some(scale as u8)),
    )))
}

/// Promote BOOLEAN (TINYINT(1)) with a signed integer as MySQL's comparison coercion does:
/// treat the boolean as SMALLINT, then take the wider signed type.
fn promote_boolean_with_signed(other: &LogicalType) -> LogicalType {
    match other {
        LogicalType::Tinyint | LogicalType::Smallint => LogicalType::Smallint,
        LogicalType::Integer => LogicalType::Integer,
        LogicalType::Bigint => LogicalType::Bigint,
        other => other.clone(),
    }
}

/// MySQL's comparison type: boolean vs text, boolean vs numeric, temporal vs numeric.
fn mysql_comparison_type(left: &LogicalType, right: &LogicalType) -> Option<LogicalType> {
    if matches!(
        (left, right),
        (
            LogicalType::Boolean,
            LogicalType::Char(_, _) | LogicalType::Varchar(_, _)
        ) | (
            LogicalType::Char(_, _) | LogicalType::Varchar(_, _),
            LogicalType::Boolean
        )
    ) {
        return Some(LogicalType::Boolean);
    }
    if matches!(left, LogicalType::Boolean) && right.is_numeric() {
        return if right.is_signed_numeric() {
            Some(promote_boolean_with_signed(right))
        } else {
            Some(right.clone())
        };
    }
    if left.is_numeric() && matches!(right, LogicalType::Boolean) {
        return if left.is_signed_numeric() {
            Some(promote_boolean_with_signed(left))
        } else {
            Some(left.clone())
        };
    }
    let is_temporal = |ty: &LogicalType| {
        matches!(
            ty,
            LogicalType::Date | LogicalType::DateTime | LogicalType::TimeStamp(_, _)
        )
    };
    let numeric = if is_temporal(left) && right.is_numeric() {
        Some(right)
    } else if left.is_numeric() && is_temporal(right) {
        Some(left)
    } else {
        None
    };
    if let Some(numeric) = numeric {
        return Some(
            if numeric.is_signed_numeric() || numeric.is_unsigned_numeric() {
                LogicalType::Bigint
            } else {
                LogicalType::Double
            },
        );
    }
    None
}

/// MySQL dialect implementation for KiteSQL.
#[derive(Debug)]
pub struct MySqlDialect {
    parser: SqlParserMySqlDialect,
}

impl MySqlDialect {
    pub fn new() -> Self {
        Self {
            parser: SqlParserMySqlDialect {},
        }
    }

    /// Rewrites one sqlparser statement in place (DIV association, LIKE, BINARY, etc.).
    fn rewrite_statement(&self, stmt: &mut Statement) -> Result<(), DatabaseError> {
        if let Statement::CreateTable(create) = stmt {
            auto_increment::rewrite_create_table(create)?;
        }
        #[cfg(feature = "hook-upsert")]
        upsert::rewrite_on_duplicate_key_update(stmt)?;

        let _ = visit_expressions_mut(stmt, |expr| {
            associate_integer_divide(expr);
            ControlFlow::<()>::Continue(())
        });
        apply_table_collation(stmt);
        let mut err = None;
        let _ = visit_expressions_mut(stmt, |expr| {
            associate_binary_operator(expr);
            if let Err(e) = expand_string_comparisons(expr) {
                err = Some(e);
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        });
        if let Some(e) = err {
            return Err(e);
        }
        let _ = visit_expressions_mut(stmt, |expr| {
            rewrite_integer_arithmetic(expr);
            nullif_zero_divisor(expr);
            if let Err(e) = rewrite_like(expr) {
                err = Some(e);
                return ControlFlow::Break(());
            }
            rewrite_comparison(expr);
            if let Expr::Cast {
                data_type, expr, ..
            } = expr
            {
                if let Err(e) = check_cast_type(data_type, expr) {
                    err = Some(e);
                    return ControlFlow::Break(());
                }
            }
            ControlFlow::Continue(())
        });
        if let Some(e) = err {
            return Err(e);
        }
        let _ = stmt.visit(&mut OrderByCollation);
        let _ = visit_expressions_mut(stmt, |expr| {
            if let Expr::Collate { expr: inner, .. } = expr {
                *expr = std::mem::replace(inner.as_mut(), Expr::value(Value::Null));
            }
            ControlFlow::<()>::Continue(())
        });
        let _ = visit_expressions_mut(stmt, |expr| {
            null_extremum(expr);
            ControlFlow::<()>::Continue(())
        });
        truthiness::rewrite(stmt);
        strip_column_collations(stmt);
        // sqlparser's Display does not escape backslashes; double them so a MySQL
        // reparse restores the original string values (needed for LIKE ESCAPE '\\').
        prepare_strings_for_mysql_display(stmt);
        Ok(())
    }
}

impl Default for MySqlDialect {
    fn default() -> Self {
        Self::new()
    }
}

impl DataTypeMapper<DataType> for MySqlDialect {
    fn map_data_type(&self, data_type: &DataType) -> Option<Result<LogicalType, DatabaseError>> {
        match data_type {
            DataType::Binary(None) => Some(Ok(LogicalType::Varbinary(None))),
            DataType::Bit(Some(1)) => Some(Ok(LogicalType::Boolean)),
            DataType::Bit(Some(_)) => Some(Ok(LogicalType::UBigint)),
            DataType::TinyText | DataType::MediumText | DataType::LongText => {
                Some(Ok(LogicalType::Varchar(None, CharLengthUnits::Characters)))
            }
            _ => None,
        }
    }

    fn map_column_type(&self, data_type: &DataType) -> Option<Result<LogicalType, DatabaseError>> {
        match data_type {
            DataType::Custom(name, _modifiers) if name.0.len() == 1 => {
                let type_name = match &name.0[0] {
                    ObjectNamePart::Identifier(ident) => &ident.value,
                    _ => {
                        return Some(Err(DatabaseError::UnsupportedStmt(format!(
                            "unsupported data type: {:?}",
                            data_type
                        ))))
                    }
                };
                if type_name.eq_ignore_ascii_case("serial") {
                    Some(Ok(LogicalType::UBigint))
                } else {
                    None
                }
            }
            _ => self.map_data_type(data_type),
        }
    }
}

impl SqlDialect for MySqlDialect {
    fn name(&self) -> &str {
        DIALECT_MYSQL
    }

    /// Parses MySQL SQL: rewrite the sqlparser AST, then lower through [`SqlParser`]
    /// (Display + reparse; kite_sql's Lower is private).
    fn parse(&self, sql: &str) -> Result<Vec<kite_sql::ast::Statement>, DatabaseError> {
        let mut statements = Parser::new(&self.parser)
            .try_with_sql(sql)?
            .parse_statements()?;
        for stmt in &mut statements {
            self.rewrite_statement(stmt)?;
        }
        let rewritten_sql = statements
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(";\n");
        SqlParser::new(&self.parser)
            .with_type_mapper(self)
            .with_set_autocommit()
            .parse(&rewritten_sql)
    }

    fn comparison_type(&self, left: &LogicalType, right: &LogicalType) -> Option<LogicalType> {
        mysql_comparison_type(left, right)
    }

    /// Inserting 0 into an `AUTO_INCREMENT` column generates the next value, as in MySQL without
    /// `NO_AUTO_VALUE_ON_ZERO`.
    fn identity_zero_generates(&self) -> bool {
        true
    }

    /// InnoDB creates the index a foreign key needs on the child when no index of the child is
    /// led by its columns (KipData/KiteSQL#454).
    fn foreign_key_creates_index(&self) -> bool {
        true
    }

    /// A number with a decimal point and no exponent is an exact DECIMAL (`1.005` rounds as
    /// 1.005, not as the nearest DOUBLE); an integer too large for BIGINT is BIGINT UNSIGNED or
    /// DECIMAL. Everything else (exponents, ordinary integers) is read the built-in way.
    fn number_literal(&self, text: &str) -> Option<Result<DataValue, DatabaseError>> {
        mysql_number_literal(text)
    }

    fn type_visitor(&self) -> &'static dyn TypeDisplayVisitor {
        &MySqlTypeNames
    }

    fn boolean_text(&self, value: bool) -> Option<&'static str> {
        Some(if value { "1" } else { "0" })
    }

    fn begin_commits_active_transaction(&self) -> bool {
        true
    }

    /// MySQL sorts NULLs first ascending and last descending.
    fn nulls_first(&self, asc: bool) -> bool {
        asc
    }

    fn plus_types(&self, left: &LogicalType, right: &LogicalType) -> ComputeTypes {
        arithmetic_types(&BinaryOperator::Plus, left, right)
    }

    fn minus_types(&self, left: &LogicalType, right: &LogicalType) -> ComputeTypes {
        arithmetic_types(&BinaryOperator::Minus, left, right)
    }

    fn multiply_types(&self, left: &LogicalType, right: &LogicalType) -> ComputeTypes {
        arithmetic_types(&BinaryOperator::Multiply, left, right)
    }

    fn divide_types(&self, left: &LogicalType, right: &LogicalType) -> ComputeTypes {
        arithmetic_types(&BinaryOperator::Divide, left, right)
    }

    fn modulo_types(&self, left: &LogicalType, right: &LogicalType) -> ComputeTypes {
        arithmetic_types(&BinaryOperator::Modulo, left, right)
    }

    /// `AVG` over exact values sums them exactly and returns a DECIMAL with four more scale
    /// digits ([`mysql_avg_type`]); every other aggregate keeps the engine's types.
    fn aggregate_types(&self, kind: AggKind, arg: &LogicalType) -> ComputeTypes {
        if !matches!(kind, AggKind::Avg) {
            return ComputeTypes::default();
        }
        match (exact_digits(arg), mysql_avg_type(arg)) {
            (Some((_, scale)), Some(result)) => ComputeTypes {
                compute: Some(LogicalType::Decimal(None, Some(scale))),
                result: Some(result),
            },
            _ => ComputeTypes::default(),
        }
    }
}

/// `left <op> right` on exact values is computed in DECIMAL and cast to MySQL's result type
/// ([`mysql_arithmetic_type`]); everything else keeps the engine's types.
fn arithmetic_types(op: &BinaryOperator, left: &LogicalType, right: &LogicalType) -> ComputeTypes {
    match mysql_arithmetic_type(op, left, right) {
        Some(result) => ComputeTypes {
            compute: Some(LogicalType::Decimal(None, None)),
            result: Some(result),
        },
        None => ComputeTypes::default(),
    }
}

/// The names `DESCRIBE` and `EXPLAIN` show for each type, as MySQL spells them.
#[derive(Debug)]
struct MySqlTypeNames;

impl TypeDisplayVisitor for MySqlTypeNames {
    fn visit_null(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("null")
    }
    fn visit_boolean(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("tinyint(1)")
    }
    fn visit_tinyint(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("tinyint")
    }
    fn visit_utinyint(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("tinyint unsigned")
    }
    fn visit_smallint(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("smallint")
    }
    fn visit_usmallint(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("smallint unsigned")
    }
    fn visit_integer(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("int")
    }
    fn visit_uinteger(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("int unsigned")
    }
    fn visit_bigint(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("bigint")
    }
    fn visit_ubigint(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("bigint unsigned")
    }
    fn visit_float(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("float")
    }
    fn visit_double(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("double")
    }
    fn visit_char(
        &self,
        len: u32,
        _unit: CharLengthUnits,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        write!(f, "char({len})")
    }
    /// An unbounded VARCHAR is how KiteSQL stores TEXT.
    fn visit_varchar(
        &self,
        len: Option<u32>,
        _unit: CharLengthUnits,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        match len {
            Some(len) => write!(f, "varchar({len})"),
            None => f.write_str("text"),
        }
    }
    fn visit_varbinary(
        &self,
        len: Option<u32>,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        match len {
            Some(len) => write!(f, "varbinary({len})"),
            None => f.write_str("blob"),
        }
    }
    fn visit_date(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("date")
    }
    fn visit_datetime(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("datetime")
    }
    fn visit_time(
        &self,
        precision: Option<u64>,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        match precision {
            Some(p) if p > 0 => write!(f, "time({p})"),
            _ => f.write_str("time"),
        }
    }
    fn visit_timestamp(
        &self,
        precision: Option<u64>,
        _zone: bool,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        match precision {
            Some(p) if p > 0 => write!(f, "timestamp({p})"),
            _ => f.write_str("timestamp"),
        }
    }
    fn visit_decimal(
        &self,
        precision: Option<u8>,
        scale: Option<u8>,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        write!(
            f,
            "decimal({},{})",
            precision.unwrap_or(10),
            scale.unwrap_or(0)
        )
    }
    fn visit_any(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("any")
    }
}

/// `GREATEST`/`LEAST` with a literal NULL argument is NULL in MySQL whatever the other arguments are.
/// The call is replaced by NULL here because a NULL-typed argument would fit several of the
/// typed overloads equally well and upstream reports such a call as ambiguous.
fn null_extremum(expr: &mut Expr) {
    let Expr::Function(function) = expr else {
        return;
    };
    let name = function.name.to_string();
    if !(name.eq_ignore_ascii_case("greatest") || name.eq_ignore_ascii_case("least")) {
        return;
    }
    let FunctionArguments::List(list) = &function.args else {
        return;
    };
    let has_null = list.args.iter().any(|arg| {
        matches!(
            arg,
            FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Value(v))) if v.value == Value::Null
        )
    });
    if has_null && list.args.len() >= 2 {
        *expr = Expr::value(Value::Null);
    }
}

/// Column `COLLATE` is not accepted by kite_sql's Lower; strip after rewrite decisions.
fn strip_column_collations(stmt: &mut Statement) {
    let Statement::CreateTable(create) = stmt else {
        return;
    };
    for column in &mut create.columns {
        column
            .options
            .retain(|option| !matches!(option.option, ColumnOption::Collation(_)));
    }
}

fn double_backslashes(value: &mut Value) {
    match value {
        Value::SingleQuotedString(s)
        | Value::DoubleQuotedString(s)
        | Value::TripleSingleQuotedString(s)
        | Value::TripleDoubleQuotedString(s) => {
            *s = s.replace('\\', "\\\\");
        }
        _ => {}
    }
}

/// Doubles backslashes in string literals so Display + MySQL reparse round-trips.
fn prepare_strings_for_mysql_display(stmt: &mut Statement) {
    let _ = visit_expressions_mut(stmt, |expr| {
        match expr {
            Expr::Value(v) => double_backslashes(&mut v.value),
            Expr::Like {
                escape_char: Some(escape),
                ..
            }
            | Expr::ILike {
                escape_char: Some(escape),
                ..
            } => double_backslashes(escape),
            _ => {}
        }
        ControlFlow::<()>::Continue(())
    });
}

/// MySQL's largest FLOAT(p) precision, DECIMAL precision and DECIMAL scale.
const MAX_FLOAT_PRECISION: u64 = 53;
const MAX_DECIMAL_PRECISION: u64 = 65;
const MAX_DECIMAL_SCALE: u64 = 30;

/// The SQL parser reads everything after `DIV` as its right operand (`7 DIV 2 + 1` as
/// `7 DIV (2 + 1)`); MySQL gives DIV the precedence of `*` and `/`, left-associative. Moves
/// the `DIV` down the right operand's left spine past every operator that binds no tighter
/// (parenthesised operands are `Expr::Nested` and stay whole).
fn associate_integer_divide(expr: &mut Expr) {
    use sqlparser::ast::BinaryOperator as Op;

    fn attach(left: Expr, right: Expr) -> Expr {
        match right {
            Expr::BinaryOp {
                left: right_left,
                op,
                right: right_right,
            } if matches!(
                op,
                Op::Multiply
                    | Op::Divide
                    | Op::Modulo
                    | Op::MyIntegerDivide
                    | Op::Plus
                    | Op::Minus
                    | Op::StringConcat
                    | Op::Eq
                    | Op::NotEq
                    | Op::Lt
                    | Op::LtEq
                    | Op::Gt
                    | Op::GtEq
                    | Op::Spaceship
                    | Op::And
                    | Op::Or
                    | Op::Xor
                    | Op::BitwiseAnd
                    | Op::BitwiseOr
                    | Op::PGBitwiseShiftLeft
                    | Op::PGBitwiseShiftRight
            ) =>
            {
                Expr::BinaryOp {
                    left: Box::new(attach(left, *right_left)),
                    op,
                    right: right_right,
                }
            }
            Expr::IsNull(inner) => Expr::IsNull(Box::new(attach(left, *inner))),
            Expr::IsNotNull(inner) => Expr::IsNotNull(Box::new(attach(left, *inner))),
            Expr::Between {
                expr: inner,
                negated,
                low,
                high,
            } => Expr::Between {
                expr: Box::new(attach(left, *inner)),
                negated,
                low,
                high,
            },
            Expr::InList {
                expr: inner,
                list,
                negated,
            } => Expr::InList {
                expr: Box::new(attach(left, *inner)),
                list,
                negated,
            },
            right => Expr::BinaryOp {
                left: Box::new(left),
                op: Op::MyIntegerDivide,
                right: Box::new(right),
            },
        }
    }

    if let Expr::BinaryOp {
        left,
        op: Op::MyIntegerDivide,
        right,
    } = expr
    {
        let left = std::mem::replace(left.as_mut(), Expr::value(Value::Null));
        let right = std::mem::replace(right.as_mut(), Expr::value(Value::Null));
        *expr = attach(left, right);
    }
}

/// `a DIV b` becomes the `div(a, b)` function (integer division, see
/// [`functions::IntegerDivide`]) and the `MOD(a, b)` function the `%` operator.
fn rewrite_integer_arithmetic(expr: &mut Expr) {
    use sqlparser::ast::{
        BinaryOperator as SqlBinaryOperator, Function, FunctionArg, FunctionArgExpr,
        FunctionArgumentList, FunctionArguments, Ident, ObjectName,
    };

    match expr {
        Expr::BinaryOp {
            left,
            op: SqlBinaryOperator::MyIntegerDivide,
            right,
        } => {
            let args = [left, right]
                .into_iter()
                .map(|e| {
                    FunctionArg::Unnamed(FunctionArgExpr::Expr(std::mem::replace(
                        e.as_mut(),
                        Expr::value(Value::Null),
                    )))
                })
                .collect();
            *expr = Expr::Function(Function {
                name: ObjectName::from(vec![Ident::new(functions::INTEGER_DIVIDE)]),
                uses_odbc_syntax: false,
                parameters: FunctionArguments::None,
                args: FunctionArguments::List(FunctionArgumentList {
                    duplicate_treatment: None,
                    args,
                    clauses: vec![],
                }),
                filter: None,
                null_treatment: None,
                over: None,
                within_group: vec![],
            });
        }
        Expr::Function(Function {
            name,
            args: FunctionArguments::List(list),
            filter: None,
            over: None,
            ..
        }) if name.0.len() == 1
            && matches!(&name.0[0], ObjectNamePart::Identifier(id) if id.value.eq_ignore_ascii_case("mod"))
            && list.duplicate_treatment.is_none()
            && list.clauses.is_empty()
            && list.args.len() == 2
            && list
                .args
                .iter()
                .all(|a| matches!(a, FunctionArg::Unnamed(FunctionArgExpr::Expr(_)))) =>
        {
            let mut operands: Vec<Box<Expr>> = std::mem::take(&mut list.args)
                .into_iter()
                .filter_map(|a| match a {
                    FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => Some(Box::new(e)),
                    _ => None,
                })
                .collect();
            let (right, left) = (operands.pop().unwrap(), operands.pop().unwrap());
            *expr = Expr::Nested(Box::new(Expr::BinaryOp {
                left,
                op: SqlBinaryOperator::Modulo,
                right,
            }));
        }
        _ => {}
    }
}

/// MySQL's `/` returns NULL for a zero divisor (`a / 0` is NULL, with a warning), where KiteSQL
/// raises a division-by-zero error. `a / b` becomes `a / NULLIF(b, 0)` in this dialect only; a
/// non-zero number literal as divisor cannot be zero and is left alone. `DIV` and `MOD` / `%`
/// already return NULL for a zero divisor.
fn nullif_zero_divisor(expr: &mut Expr) {
    use sqlparser::ast::{Function, FunctionArgumentList, Ident};

    let Expr::BinaryOp {
        op: SqlBinaryOperator::Divide,
        right,
        ..
    } = expr
    else {
        return;
    };
    fn nonzero_literal(expr: &Expr) -> bool {
        match expr {
            Expr::Nested(inner) => nonzero_literal(inner),
            Expr::UnaryOp {
                op: sqlparser::ast::UnaryOperator::Minus | sqlparser::ast::UnaryOperator::Plus,
                expr,
            } => nonzero_literal(expr),
            Expr::Value(v) => matches!(&v.value, Value::Number(n, _)
                if n.parse::<f64>().is_ok_and(|n| n != 0.0)),
            _ => false,
        }
    }
    if nonzero_literal(right) {
        return;
    }
    let divisor = std::mem::replace(right.as_mut(), Expr::value(Value::Null));
    let arg = |e: Expr| FunctionArg::Unnamed(FunctionArgExpr::Expr(e));
    **right = Expr::Function(Function {
        name: ObjectName::from(vec![Ident::new("NULLIF")]),
        uses_odbc_syntax: false,
        parameters: FunctionArguments::None,
        args: FunctionArguments::List(FunctionArgumentList {
            duplicate_treatment: None,
            args: vec![
                arg(divisor),
                arg(Expr::value(Value::Number("0".to_string(), false))),
            ],
            clauses: vec![],
        }),
        filter: None,
        null_treatment: None,
        over: None,
        within_group: vec![],
    });
}

/// MySQL `LIKE`: backslash is the default escape; case-insensitive LIKE becomes
/// `LOWER(x) LIKE LOWER(y)` (upstream has no `ILIKE`). Binary / `_bin` / `_cs` keep
/// case-sensitive `LIKE`.
fn rewrite_like(expr: &mut Expr) -> Result<(), DatabaseError> {
    let Expr::Like {
        negated,
        any,
        expr: lhs,
        pattern,
        escape_char,
    } = expr
    else {
        return Ok(());
    };
    if let (Expr::Collate { collation: l, .. }, Expr::Collate { collation: r, .. }) =
        (lhs.as_ref(), pattern.as_ref())
    {
        let (l, r) = (l.to_string(), r.to_string());
        if !l.eq_ignore_ascii_case(&r) {
            return Err(DatabaseError::InvalidValue(format!(
                "Illegal mix of collations ({l},EXPLICIT) and ({r},EXPLICIT) for operation 'like'"
            )));
        }
    }
    if escape_char.is_none() {
        // One backslash; prepare_strings_for_mysql_display doubles it for Display.
        *escape_char = Some(Value::SingleQuotedString("\\".to_string()));
    }
    let case_sensitive = is_case_sensitive(lhs) || is_case_sensitive(pattern);
    for operand in [&mut *lhs, &mut *pattern] {
        if let Expr::Collate { expr: inner, .. } = operand.as_mut() {
            *operand = inner.clone();
        }
    }
    if case_sensitive {
        for operand in [&mut *lhs, &mut *pattern] {
            if let Expr::Cast {
                data_type,
                expr: inner,
                ..
            } = operand.as_mut()
            {
                if is_binary_type(data_type) {
                    *operand = inner.clone();
                }
            }
        }
        return Ok(());
    }
    let left = std::mem::replace(lhs.as_mut(), Expr::value(Value::Null));
    let right = std::mem::replace(pattern.as_mut(), Expr::value(Value::Null));
    *expr = Expr::Like {
        negated: *negated,
        any: *any,
        expr: Box::new(lower(left)),
        pattern: Box::new(lower(right)),
        escape_char: escape_char.clone(),
    };
    Ok(())
}

/// How an operand asks text to compare.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum TextCompare {
    /// The default collation: case- and accent-insensitive.
    Default,
    /// `COLLATE …_as_ci`: accent-sensitive, case-insensitive.
    AccentSensitive,
    /// `BINARY`, `CAST(… AS BINARY)`, `COLLATE …_bin` / `…_cs` / `binary`.
    Binary,
}

fn text_compare(expr: &Expr) -> TextCompare {
    match expr {
        Expr::Collate {
            collation: name, ..
        } => {
            let name = name.to_string();
            if collation::is_binary_collation(&name) {
                TextCompare::Binary
            } else if collation::is_accent_sensitive_collation(&name) {
                TextCompare::AccentSensitive
            } else {
                TextCompare::Default
            }
        }
        Expr::Cast { data_type, .. } if is_binary_type(data_type) => TextCompare::Binary,
        Expr::Nested(inner) => text_compare(inner),
        _ => TextCompare::Default,
    }
}

fn is_binary_type(data_type: &DataType) -> bool {
    matches!(
        data_type,
        DataType::Binary(_) | DataType::Varbinary(_) | DataType::Blob(_)
    )
}

fn cast_binary(expr: Expr) -> Expr {
    Expr::Cast {
        kind: CastKind::Cast,
        expr: Box::new(expr),
        data_type: DataType::Varbinary(None),
        array: false,
        format: None,
    }
}

fn without_collate(expr: Expr) -> Expr {
    match expr {
        Expr::Collate { expr, .. } => *expr,
        Expr::Nested(inner) if matches!(inner.as_ref(), Expr::Collate { .. }) => {
            without_collate(*inner)
        }
        expr => expr,
    }
}

/// Makes the operands of one comparison compare as the strictest of them asks: with a
/// `BINARY` or `_bin` / `_cs` operand all of them compare as bytes, with an `_as_ci` one as
/// their lowercase bytes. A collation names one side but applies to the whole comparison.
fn compare_operands(operands: &mut [&mut Expr]) {
    let compare = operands
        .iter()
        .map(|expr| text_compare(expr))
        .max()
        .unwrap_or(TextCompare::Default);
    if compare == TextCompare::Default {
        return;
    }
    for operand in operands.iter_mut() {
        let expr = without_collate(std::mem::replace(*operand, Expr::value(Value::Null)));
        **operand = match compare {
            TextCompare::Binary if text_compare(&expr) == TextCompare::Binary => expr,
            TextCompare::Binary => cast_binary(expr),
            _ => cast_binary(lower(expr)),
        };
    }
}

fn lower(expr: Expr) -> Expr {
    // Cast to unbounded VARCHAR so LOWER matches the built-in's exact arg type
    // (Varchar(None)); a VARCHAR(n) column would otherwise miss the function.
    let expr = Expr::Cast {
        kind: CastKind::Cast,
        expr: Box::new(expr),
        data_type: DataType::Varchar(None),
        array: false,
        format: None,
    };
    Expr::Function(sqlparser::ast::Function {
        name: ObjectName::from(vec![sqlparser::ast::Ident::new("LOWER")]),
        uses_odbc_syntax: false,
        parameters: FunctionArguments::None,
        args: FunctionArguments::List(sqlparser::ast::FunctionArgumentList {
            duplicate_treatment: None,
            args: vec![FunctionArg::Unnamed(FunctionArgExpr::Expr(expr))],
            clauses: vec![],
        }),
        filter: None,
        null_treatment: None,
        over: None,
        within_group: vec![],
    })
}

/// Comparisons (`=`, `<>`, `<`, `<=>`, …, `IN`, `BETWEEN`) with an explicit binary or
/// case-sensitive operand compare byte-wise; the rest compare by the default collation.
fn rewrite_comparison(expr: &mut Expr) {
    match expr {
        Expr::BinaryOp {
            left,
            op:
                SqlBinaryOperator::Eq
                | SqlBinaryOperator::NotEq
                | SqlBinaryOperator::Lt
                | SqlBinaryOperator::LtEq
                | SqlBinaryOperator::Gt
                | SqlBinaryOperator::GtEq
                | SqlBinaryOperator::Spaceship,
            right,
        } => {
            compare_operands(&mut [left.as_mut(), right.as_mut()]);
        }
        Expr::InList { expr, list, .. } => {
            let mut operands = vec![expr.as_mut()];
            operands.extend(list.iter_mut());
            compare_operands(&mut operands);
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            compare_operands(&mut [expr.as_mut(), low.as_mut(), high.as_mut()]);
        }
        _ => {}
    }
}

/// `BINARY a = b` parses as `CAST((a = b) AS BINARY)`; MySQL's `BINARY` binds tighter than
/// comparisons, `LIKE`, `IN`, `BETWEEN`, `IS`, `AND` and `OR`.
fn associate_binary_operator(expr: &mut Expr) {
    let Expr::Cast {
        kind: CastKind::Cast,
        expr: inner,
        data_type: DataType::Binary(None),
        array: false,
        format: None,
    } = expr
    else {
        return;
    };
    let binds_looser = match inner.as_ref() {
        Expr::BinaryOp { op, .. } => matches!(
            op,
            SqlBinaryOperator::Eq
                | SqlBinaryOperator::NotEq
                | SqlBinaryOperator::Lt
                | SqlBinaryOperator::LtEq
                | SqlBinaryOperator::Gt
                | SqlBinaryOperator::GtEq
                | SqlBinaryOperator::Spaceship
                | SqlBinaryOperator::And
                | SqlBinaryOperator::Or
                | SqlBinaryOperator::Xor
        ),
        Expr::Like { .. }
        | Expr::ILike { .. }
        | Expr::InList { .. }
        | Expr::Between { .. }
        | Expr::IsNull(_)
        | Expr::IsNotNull(_) => true,
        _ => false,
    };
    if !binds_looser {
        return;
    }
    let mut inner = std::mem::replace(inner.as_mut(), Expr::value(Value::Null));
    let operand = match &mut inner {
        Expr::BinaryOp { left, .. } => left,
        Expr::Like { expr, .. }
        | Expr::ILike { expr, .. }
        | Expr::InList { expr, .. }
        | Expr::Between { expr, .. }
        | Expr::IsNull(expr)
        | Expr::IsNotNull(expr) => expr,
        _ => unreachable!(),
    };
    let mut cast = cast_binary(std::mem::replace(
        operand.as_mut(),
        Expr::value(Value::Null),
    ));
    associate_binary_operator(&mut cast);
    **operand = cast;
    *expr = inner;
}

/// `STRCMP(a, b)` and `FIELD(s, a, b, …)` become comparisons, so they compare by the
/// collation and honour `BINARY` operands like `=` and `<` do.
fn expand_string_comparisons(expr: &mut Expr) -> Result<(), DatabaseError> {
    let Expr::Function(function) = expr else {
        return Ok(());
    };
    if function.over.is_some() || function.name.0.len() != 1 {
        return Ok(());
    }
    let name = function.name.to_string().to_ascii_lowercase();
    if name != "strcmp" && name != "field" {
        return Ok(());
    }
    let FunctionArguments::List(list) = &function.args else {
        return Ok(());
    };
    let args = list
        .args
        .iter()
        .map(|arg| match arg {
            FunctionArg::Unnamed(FunctionArgExpr::Expr(expr)) => Some(expr.to_string()),
            _ => None,
        })
        .collect::<Option<Vec<_>>>();
    let Some(args) = args else {
        return Ok(());
    };
    let sql = match (name.as_str(), args.as_slice()) {
        ("strcmp", [a, b]) => format!(
            "CASE WHEN ({a}) = ({b}) THEN 0 WHEN ({a}) < ({b}) THEN -1 WHEN ({a}) > ({b}) THEN 1 END"
        ),
        ("field", [s, rest @ ..]) if !rest.is_empty() => {
            let mut sql = String::from("CASE");
            for (i, arg) in rest.iter().enumerate() {
                sql.push_str(&format!(" WHEN ({s}) = ({arg}) THEN {}", i + 1));
            }
            sql.push_str(" ELSE 0 END");
            sql
        }
        _ => {
            return Err(DatabaseError::InvalidValue(format!(
                "Incorrect parameter count in the call to native function '{}'",
                function.name
            )))
        }
    };
    let mut expanded = Parser::new(&SqlParserMySqlDialect {})
        .try_with_sql(&sql)
        .and_then(|mut parser| parser.parse_expr())
        .map_err(|e| DatabaseError::InvalidValue(e.to_string()))?;
    let _ = visit_expressions_mut(&mut expanded, |expr| {
        associate_binary_operator(expr);
        ControlFlow::<()>::Continue(())
    });
    *expr = Expr::Nested(Box::new(expanded));
    Ok(())
}

/// `ORDER BY x COLLATE …_bin` (or `BINARY x`) sorts by bytes; `…_as_ci` by lowercase bytes.
struct OrderByCollation;

impl VisitorMut for OrderByCollation {
    type Break = ();

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        if let Some(order_by) = &mut query.order_by {
            if let OrderByKind::Expressions(exprs) = &mut order_by.kind {
                for order_by_expr in exprs {
                    compare_operands(&mut [&mut order_by_expr.expr]);
                }
            }
        }
        ControlFlow::Continue(())
    }
}

/// A table-level `COLLATE=…_bin` / `…_cs` (or `DEFAULT COLLATE …`) applies to every text
/// column declared without its own collation.
fn apply_table_collation(stmt: &mut Statement) {
    let Statement::CreateTable(create) = stmt else {
        return;
    };
    let options = match &create.table_options {
        CreateTableOptions::Plain(options)
        | CreateTableOptions::With(options)
        | CreateTableOptions::Options(options)
        | CreateTableOptions::TableProperties(options) => options,
        CreateTableOptions::None => return,
    };
    let collation = options.iter().find_map(|option| match option {
        SqlOption::KeyValue { key, value } => {
            let key = key.value.to_ascii_lowercase();
            (key == "collate" || key == "default collate").then(|| value.to_string())
        }
        _ => None,
    });
    let Some(collation) = collation else {
        return;
    };
    if !collation::is_binary_collation(&collation) {
        return;
    }
    let collation = collation.trim_matches(|c| c == '`' || c == '"' || c == '\'');
    for column in &mut create.columns {
        let is_text = matches!(
            column.data_type,
            DataType::Char(_)
                | DataType::Character(_)
                | DataType::Varchar(_)
                | DataType::CharVarying(_)
                | DataType::CharacterVarying(_)
                | DataType::Nvarchar(_)
                | DataType::Text
                | DataType::TinyText
                | DataType::MediumText
                | DataType::LongText
                | DataType::String(_)
        );
        let has_collation = column
            .options
            .iter()
            .any(|option| matches!(option.option, ColumnOption::Collation(_)));
        if is_text && !has_collation {
            column.options.push(ColumnOptionDef {
                name: None,
                option: ColumnOption::Collation(ObjectName::from(vec![
                    sqlparser::ast::Ident::new(collation),
                ])),
            });
        }
    }
}

fn is_case_sensitive(expr: &Expr) -> bool {
    match expr {
        Expr::Collate { collation, .. } => collation::is_binary_collation(&collation.to_string()),
        Expr::Cast { data_type, .. } => matches!(
            data_type,
            DataType::Binary(_) | DataType::Varbinary(_) | DataType::Blob(_)
        ),
        Expr::Nested(inner) => is_case_sensitive(inner),
        _ => false,
    }
}

/// The target types MySQL's grammar and limits allow in `CAST(expr AS type)`:
/// `FLOAT(p)` with p <= 53 (no `FLOAT(M,D)`), plain `DOUBLE` / `REAL`, and
/// `DECIMAL(M,D)` with D <= M <= 65 and D <= 30. The messages are MySQL's.
fn check_cast_type(data_type: &DataType, expr: &Expr) -> Result<(), DatabaseError> {
    let syntax = |near: String| {
        Err(DatabaseError::InvalidValue(format!(
            "You have an error in your SQL syntax; check the manual that corresponds to your MySQL server version for the right syntax to use near '{near}'"
        )))
    };
    match data_type {
        DataType::Float(ExactNumberInfo::Precision(p)) if *p > MAX_FLOAT_PRECISION => {
            Err(DatabaseError::InvalidValue(format!(
                "Too-big precision {p} specified for 'CAST'. Maximum is {MAX_FLOAT_PRECISION}."
            )))
        }
        DataType::Float(info @ ExactNumberInfo::PrecisionAndScale(..))
        | DataType::Double(
            info @ (ExactNumberInfo::Precision(_) | ExactNumberInfo::PrecisionAndScale(..)),
        ) => syntax(info.to_string()),
        DataType::Decimal(ExactNumberInfo::PrecisionAndScale(p, s))
        | DataType::Numeric(ExactNumberInfo::PrecisionAndScale(p, s))
        | DataType::Dec(ExactNumberInfo::PrecisionAndScale(p, s)) => {
            let (p, s) = (*p, *s as u64);
            if p > MAX_DECIMAL_PRECISION {
                Err(DatabaseError::InvalidValue(format!(
                    "Too-big precision {p} specified for '{expr}'. Maximum is {MAX_DECIMAL_PRECISION}."
                )))
            } else if s > MAX_DECIMAL_SCALE {
                Err(DatabaseError::InvalidValue(format!(
                    "Too big scale {s} specified for '{expr}'. Maximum is {MAX_DECIMAL_SCALE}."
                )))
            } else if s > p {
                Err(DatabaseError::InvalidValue(format!(
                    "For float(M,D), double(M,D) or decimal(M,D), M must be >= D (column '{expr}')."
                )))
            } else {
                Ok(())
            }
        }
        DataType::Decimal(ExactNumberInfo::Precision(p))
        | DataType::Numeric(ExactNumberInfo::Precision(p))
        | DataType::Dec(ExactNumberInfo::Precision(p))
            if *p > MAX_DECIMAL_PRECISION =>
        {
            Err(DatabaseError::InvalidValue(format!(
                "Too-big precision {p} specified for '{expr}'. Maximum is {MAX_DECIMAL_PRECISION}."
            )))
        }
        _ => Ok(()),
    }
}

/// Extension trait for `DataBaseBuilder` to add MySQL support.
pub trait MySqlBuilderExt {
    /// Sets the MySQL dialect on this builder.
    ///
    /// # Example
    ///
    /// ```rust
    /// use kite_sql::db::DataBaseBuilder;
    /// use kite_sql_mysql::MySqlBuilderExt;
    ///
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let mut database = DataBaseBuilder::path(".")
    ///     .with_mysql()
    ///     .build_in_memory()?;
    ///
    /// database.ddl("CREATE TABLE users (id INT PRIMARY KEY, name VARCHAR(50))")?;
    /// # Ok(())
    /// # }
    /// ```
    fn with_mysql(self) -> kite_sql::db::DataBaseBuilder<MySqlDialect>;
}

impl<D: SqlDialect> MySqlBuilderExt for kite_sql::db::DataBaseBuilder<D> {
    fn with_mysql(self) -> kite_sql::db::DataBaseBuilder<MySqlDialect> {
        self.dialect(MySqlDialect::new())
    }
}

/// Loads MySQL scalar functions into `db` via [`CatalogKind::ScalarFunction`].
#[cfg(not(feature = "async"))]
pub fn install_mysql_functions<S: kite_sql::storage::Storage, D: SqlDialect>(
    db: &mut kite_sql::db::Database<S, D>,
) -> Result<(), DatabaseError> {
    for function in MySqlFunctions::scalar_functions() {
        db.load(kite_sql::db::CatalogKind::ScalarFunction(function))?;
    }
    Ok(())
}

/// Loads MySQL scalar functions into `db` via [`CatalogKind::ScalarFunction`] (the `async` feature
/// builds against KiteSQL's async storage API, where `Database::load` is a future).
#[cfg(feature = "async")]
pub async fn install_mysql_functions<S: kite_sql::storage::Storage, D: SqlDialect>(
    db: &mut kite_sql::db::Database<S, D>,
) -> Result<(), DatabaseError> {
    for function in MySqlFunctions::scalar_functions() {
        db.load(kite_sql::db::CatalogKind::ScalarFunction(function))
            .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn avg_type_adds_div_precision_increment() {
        let decimal = |p, s| Some(LogicalType::Decimal(Some(p), Some(s)));
        // Types as MySQL 8.0 reports them for CREATE TABLE ... AS SELECT AVG(col).
        assert_eq!(mysql_avg_type(&LogicalType::Boolean), decimal(7, 4));
        assert_eq!(mysql_avg_type(&LogicalType::Tinyint), decimal(7, 4));
        assert_eq!(mysql_avg_type(&LogicalType::Smallint), decimal(9, 4));
        assert_eq!(mysql_avg_type(&LogicalType::Integer), decimal(14, 4));
        assert_eq!(mysql_avg_type(&LogicalType::Bigint), decimal(23, 4));
        assert_eq!(mysql_avg_type(&LogicalType::UBigint), decimal(24, 4));
        assert_eq!(
            mysql_avg_type(&LogicalType::Decimal(Some(10), Some(2))),
            decimal(14, 6)
        );
        assert_eq!(
            mysql_avg_type(&LogicalType::Decimal(Some(5), None)),
            decimal(9, 4)
        );
        assert_eq!(
            mysql_avg_type(&LogicalType::Decimal(Some(30), Some(28))),
            decimal(34, 30)
        );
        assert_eq!(
            mysql_avg_type(&LogicalType::Decimal(Some(65), Some(30))),
            decimal(65, 30)
        );
        assert_eq!(mysql_avg_type(&LogicalType::Double), None);
        assert_eq!(mysql_avg_type(&LogicalType::Float), None);
        assert_eq!(
            mysql_avg_type(&LogicalType::Varchar(None, CharLengthUnits::Characters)),
            None
        );
    }

    #[test]
    fn arithmetic_type_follows_mysql() {
        let decimal = |p, s| LogicalType::Decimal(Some(p), Some(s));
        let int = LogicalType::Integer;
        let (d, e) = (decimal(10, 2), decimal(8, 3));
        let ty = |op, l: &LogicalType, r: &LogicalType| mysql_arithmetic_type(&op, l, r);
        // Types as MySQL 8.0 reports them for CREATE TABLE ... AS SELECT with an INT column
        // i, a DECIMAL(10,2) column d and a DECIMAL(8,3) column e.
        assert_eq!(ty(BinaryOperator::Divide, &int, &int), Some(decimal(14, 4)));
        assert_eq!(ty(BinaryOperator::Multiply, &d, &e), Some(decimal(18, 5)));
        assert_eq!(ty(BinaryOperator::Plus, &d, &int), Some(decimal(13, 2)));
        assert_eq!(ty(BinaryOperator::Modulo, &d, &e), Some(decimal(10, 3)));
        assert_eq!(ty(BinaryOperator::Divide, &d, &e), Some(decimal(17, 6)));
        assert_eq!(ty(BinaryOperator::Minus, &d, &e), Some(decimal(12, 3)));
        assert_eq!(ty(BinaryOperator::Modulo, &int, &d), Some(decimal(10, 2)));
        // Integer + - * % and anything involving DOUBLE keep the engine's types.
        assert_eq!(ty(BinaryOperator::Plus, &int, &int), None);
        assert_eq!(ty(BinaryOperator::Modulo, &int, &int), None);
        assert_eq!(ty(BinaryOperator::Divide, &d, &LogicalType::Double), None);
        assert_eq!(
            ty(
                BinaryOperator::Multiply,
                &LogicalType::Decimal(None, None),
                &d
            ),
            Some(LogicalType::Decimal(None, None))
        );
        assert_eq!(
            ty(BinaryOperator::Multiply, &decimal(65, 30), &decimal(65, 30)),
            Some(decimal(65, 30))
        );
    }

    #[test]
    fn number_literals_follow_mysql() {
        let literal = |text: &str| mysql_number_literal_typed(text).map(|r| r.unwrap());
        let decimal = |v: &str, p, s| {
            Some((
                DataValue::Decimal(v.parse().unwrap()),
                LogicalType::Decimal(Some(p), Some(s)),
            ))
        };
        assert_eq!(literal("0.1"), decimal("0.1", 1, 1));
        assert_eq!(literal(".5"), decimal("0.5", 1, 1));
        assert_eq!(literal("5."), decimal("5", 1, 0));
        assert_eq!(literal("00012.340"), decimal("12.340", 5, 3));
        assert_eq!(literal("-1.50"), decimal("-1.50", 3, 2));
        assert_eq!(literal("42"), None);
        assert_eq!(literal("-9223372036854775808"), None);
        assert_eq!(
            literal("18446744073709551615"),
            Some((DataValue::UInt64(u64::MAX), LogicalType::UBigint))
        );
        assert_eq!(literal("1e2"), None);
        assert_eq!(literal("1.5E-3"), None);
        assert_eq!(literal("1.00000000000000000000000000001"), None);
    }

    #[test]
    fn comparison_type_follows_mysql() {
        let ty = mysql_comparison_type;
        assert_eq!(
            ty(
                &LogicalType::Boolean,
                &LogicalType::Varchar(None, CharLengthUnits::Characters)
            ),
            Some(LogicalType::Boolean)
        );
        assert_eq!(
            ty(
                &LogicalType::Char(1, CharLengthUnits::Characters),
                &LogicalType::Boolean
            ),
            Some(LogicalType::Boolean)
        );
        assert_eq!(
            ty(&LogicalType::Boolean, &LogicalType::Tinyint),
            Some(LogicalType::Smallint)
        );
        assert_eq!(
            ty(&LogicalType::Integer, &LogicalType::Boolean),
            Some(LogicalType::Integer)
        );
        assert_eq!(
            ty(&LogicalType::Boolean, &LogicalType::UInteger),
            Some(LogicalType::UInteger)
        );
        assert_eq!(
            ty(&LogicalType::Boolean, &LogicalType::Double),
            Some(LogicalType::Double)
        );
        assert_eq!(
            ty(&LogicalType::Date, &LogicalType::Integer),
            Some(LogicalType::Bigint)
        );
        assert_eq!(
            ty(&LogicalType::Double, &LogicalType::DateTime),
            Some(LogicalType::Double)
        );
        assert_eq!(ty(&LogicalType::Integer, &LogicalType::Integer), None);
    }
}
