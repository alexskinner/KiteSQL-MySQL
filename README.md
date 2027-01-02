# kite_sql_mysql

MySQL dialect support for [KiteSQL](https://github.com/KipData/KiteSQL)[^trademark].

[^trademark]: See the [Trademark Notice](#trademark-notice) section below.

## Overview

This crate provides MySQL-specific functionality for KiteSQL through its pluggable [`SqlDialect`](https://github.com/KipData/KiteSQL) API. It enables KiteSQL to parse and execute MySQL-specific SQL syntax, type mappings, and (where upstream hooks allow) functions and collation rules.

## Installation

Add this to your `Cargo.toml`:

```toml
[dependencies]
kite_sql = { git = "https://github.com/KipData/KiteSQL", rev = "5f6e42eeedb01fa53c7402e34ced657e450e3ffb" }
kite_sql_mysql = { git = "https://github.com/alexskinner/KiteSQL-MySQL" }
```

## Usage

Use `with_mysql()` to set the dialect, then `install_mysql_functions` to register MySQL scalar functions through `Database::load`:

```rust
use kite_sql::db::DataBaseBuilder;
use kite_sql_mysql::{install_mysql_functions, MySqlBuilderExt};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut database = DataBaseBuilder::path(".")
        .with_mysql()
        .build_in_memory()?;
    install_mysql_functions(&mut database)?;

    // Now you can use MySQL-specific types and syntax
    database.ddl("CREATE TABLE users (
        id INT PRIMARY KEY,
        name VARCHAR(100),
        bio MEDIUMTEXT
    )")?;
    
    database.run("INSERT INTO users (id, name, bio) VALUES (1, 'Alice', 'Software developer')")?
        .done()?;
    
    let mut result = database.run("SELECT * FROM users WHERE id = 1")?;
    if let Some(tuple) = result.next_tuple(|_, tuple| tuple.clone())? {
        println!("{:?}", tuple);
    }
    result.done()?;

    Ok(())
}
```

## Upstream status

Pinned to [KipData/KiteSQL](https://github.com/KipData/KiteSQL) `main` (`5f6e42ee`). The **default** feature set uses only hooks that already exist upstream and is what CI builds and tests.

| Cargo feature | MySQL behaviour | Upstream hook / issue |
| --- | --- | --- |
| *(default)* | `SqlDialect::parse` with sqlparser MySQL + rewrite, `DataTypeMapper`, `comparison_type`, `boolean_text`, `begin_commits_active_transaction`, `SqlParser::with_set_autocommit`, prefix indexes, `nulls_first`, arithmetic and AVG result types, identity columns with `identity_zero_generates`, exact DECIMAL literals via `number_literal`, the `TypeDisplayVisitor` (DESCRIBE type names), qualified `SET` targets in joined `UPDATE`, scalar functions via `Database::load` (implicit-cast resolution, `Any` and variadic parameters), user-defined aggregates via `CatalogKind::AggFunction`, foreign keys that create the child index via `foreign_key_creates_index`, `ON DELETE` / `ON UPDATE` CASCADE, SET NULL and SET DEFAULT | [#404](https://github.com/KipData/KiteSQL/pull/404), [#406](https://github.com/KipData/KiteSQL/pull/406), [#407](https://github.com/KipData/KiteSQL/pull/407), [#409](https://github.com/KipData/KiteSQL/pull/409), [#410](https://github.com/KipData/KiteSQL/pull/410), [#437](https://github.com/KipData/KiteSQL/pull/437), [#433](https://github.com/KipData/KiteSQL/pull/433), [#440](https://github.com/KipData/KiteSQL/pull/440), [#442](https://github.com/KipData/KiteSQL/pull/442), [#443](https://github.com/KipData/KiteSQL/pull/443), [#444](https://github.com/KipData/KiteSQL/pull/444), [#450](https://github.com/KipData/KiteSQL/pull/450), [#453](https://github.com/KipData/KiteSQL/pull/453), [#454](https://github.com/KipData/KiteSQL/pull/454), [#456](https://github.com/KipData/KiteSQL/pull/456), [#457](https://github.com/KipData/KiteSQL/pull/457), [#459](https://github.com/KipData/KiteSQL/pull/459), [#462](https://github.com/KipData/KiteSQL/pull/462), [#464](https://github.com/KipData/KiteSQL/pull/464) |
| `hook-functions` | Fork-only trait methods (`accepts_any_args`, `return_type_for`) kept for the fork build; nothing in the default build needs it any more | none: `GREATEST`/`LEAST` and `ROUND` over any type now use variadic and `Any` overloads ([#423](https://github.com/KipData/KiteSQL/pull/423)) |
| `hook-collation` | `utf8mb4_0900_ai_ci` text comparison keys | Dialect collation hooks (`text_collation` / binary-collation detection) |
| `hook-diagnostics` | MySQL warning/error codes (e.g. 1365) and statement policies | Diagnostics / `map_diagnostic` / `StatementPolicy` hooks ([#432](https://github.com/KipData/KiteSQL/pull/432) was closed unmerged; the engine reports no warnings) |
| `hook-upsert` | `ON DUPLICATE KEY UPDATE` → `ON CONFLICT DO UPDATE` (empty target); `VALUES(col)` / insert row alias → `EXCLUDED.col` | Core upsert on [alexskinner/KiteSQL `feat/upsert-on-conflict`](https://github.com/alexskinner/KiteSQL/tree/feat/upsert-on-conflict) @ `7de8841` (based on KipData `5f6e42ee`; draft upstream PR pending). Without that branch, KipData main still rejects `ON CONFLICT` / `ON DUPLICATE KEY UPDATE`. |

Build with the `async` feature against KiteSQL's async storage API (SlateDB, `kite_sql/async`): `install_mysql_functions` is then an `async fn` (`install_mysql_functions(&mut db).await`), because `Database::load` is a future there. The `async` feature excludes the sync storages and cannot be combined with `lmdb`/`rocksdb`.

Optional `hook-*` features keep the MySQL-side code paths ready. `hook-collation` / `hook-diagnostics` / `hook-functions` still need upstream APIs that are not on KipData main. `hook-upsert` compiles against KipData main (the rewrite uses only sqlparser) but **executes** only when `kite_sql` is the upsert branch above; CI's upsert job patches the dependency and runs `tests/slt_upsert.rs`. Locally:

```toml
# .cargo/config.toml (or Cargo.toml [patch])
[patch."https://github.com/KipData/KiteSQL"]
kite_sql = { git = "https://github.com/alexskinner/KiteSQL", rev = "7de884111732afc1d1ca0a66409d06853342d446" }
```

```bash
cargo test --features hook-upsert --test slt_upsert
```

Statement undo-log support (draft [#431](https://github.com/KipData/KiteSQL/pull/431), open) is likewise waiting on upstream and is not exposed yet. User-defined aggregates ([#437](https://github.com/KipData/KiteSQL/pull/437)) work under the MySQL dialect; this crate does not register any itself, so register one with `Database::load(CatalogKind::AggFunction(..))` (see `tests/mysql_udaf.rs`).

## Features

### MySQL Type Mappings (default)

- **Text Types**: `TINYTEXT`, `MEDIUMTEXT`, `LONGTEXT` → `VARCHAR` without length limit
- **Bit Types**: 
  - `BIT(1)` → `BOOLEAN`
  - `BIT(n)` (n > 1) → `UBIGINT`
- **Serial Type**: `SERIAL` → `BIGINT` identity column, NOT NULL and UNIQUE (see AUTO_INCREMENT below)
- **Display types**: `DESCRIBE` shows the KiteSQL type behind a MySQL type (`mediumtext` shows as `varchar`, `bit(1)` as `boolean`); the declared spelling is not kept, since the engine stores no per-column display type
- **Integer Display Width**: `TINYINT(1)` and other display widths parse as expected

### Comparison coercion and boolean text (default)

- Boolean vs text/number and temporal vs number comparison casts via `SqlDialect::comparison_type`
- `CAST(true AS VARCHAR)` renders as `1` / `0` via `boolean_text`
- `BEGIN` commits an open session transaction (`begin_commits_active_transaction`); `SET autocommit` is accepted through `SqlParser::with_set_autocommit`

### AUTO_INCREMENT (default)

`AUTO_INCREMENT` and `SERIAL` columns are KiteSQL identity columns ([#433](https://github.com/KipData/KiteSQL/pull/433)): a per-table counter fills a NULL or omitted value, an explicit larger value moves the counter, and values are never reused (the counter survives a restart). `CREATE TABLE` is rewritten so MySQL's spellings reach it:

- An explicit `0` generates the next value like NULL (`identity_zero_generates`), as MySQL does.
- Identity columns must be signed, so `INT UNSIGNED AUTO_INCREMENT` and `SERIAL` become `INT` / `BIGINT` identity columns (the largest value is the signed maximum).
- An auto column must be a key and a table has at most one (MySQL error 1075); an explicit `NULL` on one is rejected (1171).
- The table option `AUTO_INCREMENT = n` is accepted and ignored: KiteSQL has no start value, so the counter starts at 1. An embedding that needs it can insert `n - 1` and delete that row.
- Not available: `LAST_INSERT_ID()` (KiteSQL does not report generated values, so the embedding tracks it), the `DEFAULT` keyword for an identity column (use NULL or omit it), and adding an identity column with `ALTER TABLE`.

### Exact-Value Arithmetic and AVG (default)

Through the dialect's `plus_types`, `minus_types`, `multiply_types`, `divide_types`, `modulo_types` and `aggregate_types` settings ([#428](https://github.com/KipData/KiteSQL/pull/428)):

- **Division**: `/` on exact values (integers and `DECIMAL`) produces `DECIMAL` with scale = dividend scale + 4, so `7 / 2` is `3.5` and `1 / 3` is `0.3333`
- **Arithmetic Operations** when an operand is `DECIMAL`:
  - `*` adds operand scales (`DECIMAL(10,2) * DECIMAL(5,3)` has scale 5)
  - `+`, `-`, `%` keep the larger scale
  - Integer `+`, `-`, `*`, `%` keep the engine's integer types; `FLOAT`, `DOUBLE` and string operands keep the engine's `DOUBLE` arithmetic
- **AVG** of an exact value is `DECIMAL(p + 4, s + 4)` (at most `DECIMAL(65,30)`); other arguments give `DOUBLE`
- **Rounding**: results are rounded to the result scale, half away from zero, but not padded with trailing zeros (`1.875` for a scale of 6, where MySQL shows `1.875000`)
- **Integer Division**: `DIV` performs integer division, truncating toward zero, with the precedence of `*` and `/`

### Exact Decimal Literals and Division by Zero (default)

- Numbers with a decimal point and no exponent (`0.1`, `.5`, `2.50`) are exact `DECIMAL` values through the dialect's `number_literal` ([#443](https://github.com/KipData/KiteSQL/pull/443)), so `0.1 + 0.2 = 0.3` exactly and `ROUND(1.005, 2)` is `1.01`. Integers beyond `BIGINT` read as `BIGINT UNSIGNED`. A literal's `DECIMAL` type carries no precision or scale (a value is only a value), so `7.0 / 2` is `3.5` where MySQL shows `3.50000`.
- **Division by zero** returns `NULL`: `a / b` is rewritten to `a / NULLIF(b, 0)`, in this dialect only (`DIV`, `MOD` and `%` by zero are already `NULL`; other dialects keep their error). MySQL also adds warning 1365 in strict-off modes; the engine reports no warnings, so that is not modelled.
- **Precision Limits**: Values hold up to 28 significant digits
- Chained `/` rounds at each step (`1 / 3 / 3` is `0.11110000`, MySQL `0.11111111`).

### MySQL Collation (`hook-collation`)

Text comparison follows MySQL 8's default collation: case- and accent-insensitive, NO PAD:
- `'Smith' = 'SMITH'`, `'é' = 'e'`, `'ß' = 'ss'`
- `'a' <> 'a '` (trailing spaces matter)

**LIKE** is rewritten case-insensitively by default unless an operand is marked binary, and supports:
- `ESCAPE` clause for custom escape characters
- Standard `%` and `_` wildcards

### MySQL Functions

Default build registers implementations through `Database::load` (for example `REPLACE`, `CONCAT` and `CONCAT_WS` with any number of arguments of any type, `LENGTH`, `HEX` and `ISNULL` over any type, `ROUND`, `UUID`). `GREATEST`/`LEAST` take any number of arguments: one variadic overload per result type (integers, DOUBLE, DECIMAL, DATE/DATETIME/TIMESTAMP/TIME, and VARCHAR for strings and mixes), so the result type follows the arguments. Two differences from MySQL remain: a DOUBLE mixed with DECIMAL returns DECIMAL, and BOOLEAN arguments return text. `ROUND` also takes strings and booleans, rounded as DOUBLE.

### NULL Ordering (default)

Results order NULLs as MySQL does: NULLs first when ascending, NULLs last when descending, through the dialect's `nulls_first` setting ([#427](https://github.com/KipData/KiteSQL/pull/427)).

### Foreign Keys (default)

KiteSQL foreign keys ([#450](https://github.com/KipData/KiteSQL/pull/450), [#453](https://github.com/KipData/KiteSQL/pull/453), [#456](https://github.com/KipData/KiteSQL/pull/456), [#459](https://github.com/KipData/KiteSQL/pull/459), [#464](https://github.com/KipData/KiteSQL/pull/464)) run under the MySQL dialect. MySQL/InnoDB creates the index a foreign key needs on the child when no index of the child is led by its columns, so this dialect returns `true` from `foreign_key_creates_index` ([#454](https://github.com/KipData/KiteSQL/pull/454)):

- `CREATE TABLE c (id INT PRIMARY KEY, pid INT REFERENCES p(id))` creates `pid_index`
- `FOREIGN KEY fk_idx (pid) REFERENCES p(id)` names the created index `fk_idx`
- An existing index led by the foreign key columns is used instead; `ALTER TABLE ADD FOREIGN KEY` fills a newly created index with the rows already in the table
- Dropping the foreign key keeps the index; the index cannot be dropped while the foreign key needs it

`ON DELETE` and `ON UPDATE` support `RESTRICT` / `NO ACTION` (default), `CASCADE`, `SET NULL` and `SET DEFAULT`. Self-referencing `ON UPDATE CASCADE` works between distinct rows (tree tables such as pages and asset folders). An `ON UPDATE` action cannot change a child primary key column; self-referencing `ON UPDATE SET NULL` / `SET DEFAULT` are rejected; `REPLACE` treats `ON UPDATE` actions as `RESTRICT`. KiteSQL accepts `ON UPDATE SET DEFAULT` where InnoDB rejects it.

### Warning Codes (`hook-diagnostics`)

Division by zero and numeric truncation generate MySQL-compatible warning codes (1365).

### ON DUPLICATE KEY UPDATE (`hook-upsert`)

With `hook-upsert` and kite_sql's `feat/upsert-on-conflict` branch, `INSERT ... ON DUPLICATE KEY UPDATE` is lowered to `INSERT ... ON CONFLICT DO UPDATE` with an empty conflict target (any primary or unique key). `VALUES(col)` and the MySQL 8 insert row alias (`AS new`) become `EXCLUDED.col`. Unqualified SET columns read the existing row.

Supported for my application's common upserts (primary / unique conflicts, `VALUES()`, row alias, updating a primary key, same-statement multi-row conflicts). Clear errors for: insert row-alias column lists (`AS n (a, b, c)`), SET assignments that read a column assigned earlier in the same clause (MySQL left-to-right; kite_sql does not), and the core's rejected forms (`DO NOTHING`, `DO UPDATE WHERE`, `INSERT ... SELECT` from the target table).

**Affected rows:** kite_sql reports **1 per input row**. MySQL's 1 (insert) / 2 (changed update) / 0 (unchanged update) needs a core change and is not provided here.

## Limitations

Not yet modeled, or gated on upstream hooks:
- Full Unicode Collation Algorithm for punctuation/symbol ordering
- Some collation edge cases in `GROUP BY`, `DISTINCT`, `UNION` on `_bin`/`_cs` columns
- Accent folding in `LIKE`
- Per-column collation metadata beyond "byte-wise or not"
- Error 1267 (illegal mix of collations) outside `LIKE`
- MySQL affected-row counts for `ON DUPLICATE KEY UPDATE` (0 / 1 / 2); kite_sql reports 1 per input row (`hook-upsert`)
- Left-to-right SET chains that read a column assigned earlier in the same `ON DUPLICATE KEY UPDATE` clause (`hook-upsert` rejects them)
- Insert row-alias column lists `AS alias (c1, c2, …)` with `ON DUPLICATE KEY UPDATE`
- Declared display types (`bit(1)`, `mediumtext`) in `DESCRIBE`
- Statement undo log (draft #431)
- `ON UPDATE` cannot change a child primary key column (including `CASCADE`); self-referencing `ON UPDATE SET NULL` / `SET DEFAULT` are unsupported; `REPLACE` treats `ON UPDATE` actions as `RESTRICT`
- `MATCH FULL` / `PARTIAL` and `DEFERRABLE` foreign keys
- Failed write statements abort the open transaction ([#462](https://github.com/KipData/KiteSQL/pull/462)): after a failed `INSERT` / `UPDATE` / `DELETE` / `COPY FROM` inside `BEGIN`, further statements and `COMMIT` return `DatabaseError::TransactionAborted` until `ROLLBACK`. MySQL normally keeps the transaction open after a failed statement; callers that expect MySQL's behaviour must `ROLLBACK` (or start a new session transaction) before continuing

## See Also

- [KiteSQL](https://github.com/KipData/KiteSQL)
- [KiteSQL API documentation](https://docs.rs/kite_sql)
- [SQL dialects in KiteSQL](https://github.com/KipData/KiteSQL/blob/main/docs/features.md)

## Trademark Notice

**MySQL is a registered trademark of Oracle Corporation and/or its affiliates.** KiteSQL-MySQL is an independent open source project and is not affiliated with, sponsored by, or endorsed by Oracle Corporation. The name "MySQL" is used only to describe the SQL dialect and syntax this crate aims to be compatible with.

## License

Licensed under the Apache License, Version 2.0. See the LICENSE file for details.

This software builds upon KiteSQL, which is also licensed under Apache 2.0 and is Copyright (c) 2024 KipData and contributors.
