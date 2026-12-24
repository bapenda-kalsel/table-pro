use super::{qi, MysqlDriver};
use crate::drivers::common::{self, Dialect};
use crate::errors::{AppError, AppResult};
use sqlparser::dialect::MySqlDialect;
use sqlparser::tokenizer::{Location, Token, TokenWithSpan, Tokenizer};
use sqlx::{Connection, MySqlConnection, Row};
use std::collections::{BTreeMap, BTreeSet};

pub(super) async fn dump(driver: &MysqlDriver) -> AppResult<String> {
    let mut conn = driver.pool.acquire().await?;
    conn.close_on_drop();
    sqlx::query("SET SESSION time_zone = '+00:00'")
        .execute(&mut *conn)
        .await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        .execute(&mut *conn)
        .await?;
    let mut tx = conn
        .begin_with("START TRANSACTION WITH CONSISTENT SNAPSHOT, READ ONLY")
        .await?;
    let tables = sqlx::query(
        "SELECT TABLE_NAME, ENGINE FROM information_schema.TABLES
         WHERE TABLE_SCHEMA = DATABASE() AND TABLE_TYPE = 'BASE TABLE' ORDER BY TABLE_NAME",
    )
    .fetch_all(&mut *tx)
    .await?;
    let mut table_dumps = Vec::new();
    let mut transactional = true;
    for row in tables {
        let table: &str = row.try_get_unchecked("TABLE_NAME")?;
        let engine: &str = row.try_get_unchecked("ENGINE")?;
        transactional &= engine.eq_ignore_ascii_case("InnoDB");
        let quoted = qi(table);
        let ddl: String = sqlx::query(&format!("SHOW CREATE TABLE {quoted}"))
            .fetch_one(&mut *tx)
            .await?
            .try_get(1)?;
        let columns = MysqlDriver::writable_columns(&mut tx, &driver.database, table).await?;
        let rows = sqlx::query(&format!("SELECT {columns} FROM {quoted}"))
            .fetch_all(&mut *tx)
            .await?;
        table_dumps.push(common::table_dump(
            Dialect::Backtick,
            &quoted,
            Some(&ddl),
            rows.iter().map(MysqlDriver::sql_row),
        )?);
    }
    let mut extras = view_ddls(&mut tx, &driver.database).await?;
    let triggers = sqlx::query(
        "SELECT TRIGGER_NAME, EVENT_MANIPULATION, ACTION_TIMING, ACTION_STATEMENT, EVENT_OBJECT_TABLE
         FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = DATABASE()
         ORDER BY EVENT_OBJECT_TABLE, ACTION_TIMING, EVENT_MANIPULATION, ACTION_ORDER",
    )
    .fetch_all(&mut *tx).await?;
    for row in triggers {
        let (body, _) =
            localize_identifiers(row.try_get_unchecked("ACTION_STATEMENT")?, &driver.database)?;
        extras.push(format!(
            "CREATE TRIGGER {} {} {} ON {} FOR EACH ROW {body}",
            qi(row.try_get_unchecked("TRIGGER_NAME")?),
            row.try_get_unchecked::<&str, _>("ACTION_TIMING")?,
            row.try_get_unchecked::<&str, _>("EVENT_MANIPULATION")?,
            qi(row.try_get_unchecked("EVENT_OBJECT_TABLE")?),
        ));
    }
    let routine_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = DATABASE()",
    )
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    conn.close().await?;

    let mut content = String::from(
        "-- WARNING: Stored routines, events, grants and original definers are outside this backup.\n",
    );
    if routine_count > 0 {
        content.push_str("-- WARNING: Source routines were found. Install required routines before restoring dependent views or triggers.\n");
    }
    if !transactional {
        content.push_str(
            "-- WARNING: Non-InnoDB tables may have changed while their rows were read.\n",
        );
    }
    content.push_str(&common::database_dump(
        Dialect::Backtick,
        &table_dumps,
        &extras,
    ));
    Ok(content)
}

async fn view_ddls(conn: &mut MySqlConnection, schema: &str) -> AppResult<Vec<String>> {
    let rows = sqlx::query(
        "SELECT TABLE_NAME, VIEW_DEFINITION, CHECK_OPTION, SECURITY_TYPE
         FROM information_schema.VIEWS WHERE TABLE_SCHEMA = DATABASE() ORDER BY TABLE_NAME",
    )
    .fetch_all(conn)
    .await?;
    let mut pending = BTreeMap::new();
    for row in rows {
        let name: String = row.try_get_unchecked("TABLE_NAME")?;
        let (query, references) =
            localize_identifiers(row.try_get_unchecked("VIEW_DEFINITION")?, schema)?;
        let security: &str = row.try_get_unchecked("SECURITY_TYPE")?;
        let check = match row.try_get_unchecked::<&str, _>("CHECK_OPTION")? {
            "LOCAL" => " WITH LOCAL CHECK OPTION",
            "CASCADED" => " WITH CASCADED CHECK OPTION",
            _ => "",
        };
        let ddl = format!(
            "CREATE SQL SECURITY {security} VIEW {} AS {query}{check}",
            qi(&name)
        );
        pending.insert(name, (ddl, references));
    }
    let mut ordered = Vec::new();
    while !pending.is_empty() {
        let name = pending
            .iter()
            .find(|(name, (_, references))| {
                references
                    .iter()
                    .all(|r| r == *name || !pending.contains_key(r))
            })
            .map(|(name, _)| name.clone())
            .ok_or_else(|| AppError::unsupported("Cannot order MySQL view dependencies"))?;
        let (ddl, _) = pending.remove(&name).unwrap();
        ordered.push(ddl);
    }
    Ok(ordered)
}

/// Whether the name starting at `i` stands where SQL expects a table: after
/// `FROM`, `JOIN`, `UPDATE` and similar, or later in such a comma list.
/// An alias may share the schema's name, so select lists must not match.
fn names_a_relation(tokens: &[&TokenWithSpan], i: usize) -> bool {
    let word = |j: usize| match &tokens[j].token {
        Token::Word(w) if w.quote_style.is_none() => w.value.to_ascii_uppercase(),
        _ => String::new(),
    };
    // `ON DUPLICATE KEY UPDATE` assigns columns.
    let starts_list = |j: usize| match word(j).as_str() {
        "FROM" | "DELETE" => true,
        "UPDATE" => j == 0 || word(j - 1) != "KEY",
        _ => false,
    };
    let mut j = i;
    while j > 0
        && (tokens[j - 1].token == Token::LParen
            || matches!(word(j - 1).as_str(), "IGNORE" | "QUICK" | "LOW_PRIORITY"))
    {
        j -= 1;
    }
    let Some(before) = j.checked_sub(1) else {
        return false;
    };
    if starts_list(before)
        || matches!(
            word(before).as_str(),
            "JOIN" | "STRAIGHT_JOIN" | "INTO" | "TABLE"
        )
    {
        return true;
    }
    if tokens[before].token != Token::Comma {
        return false;
    }
    let mut depth = 0;
    for k in (0..before).rev() {
        match tokens[k].token {
            Token::RParen => depth += 1,
            Token::LParen if depth == 0 => return false,
            Token::LParen => depth -= 1,
            _ if depth > 0 => {}
            Token::SemiColon => return false,
            _ if starts_list(k) => return true,
            _ => {
                if matches!(
                    word(k).as_str(),
                    "SELECT" | "WHERE" | "SET" | "BY" | "HAVING" | "VALUES" | "LIMIT" | "UPDATE"
                ) {
                    return false;
                }
            }
        }
    }
    false
}

/// The server's canonical view definitions name local relations with a
/// schema qualifier. Preserve strings and comments while making the schema
/// portable and collecting those relation references for view ordering.
fn localize_identifiers(sql: &str, schema: &str) -> AppResult<(String, BTreeSet<String>)> {
    let tokens = Tokenizer::new(&MySqlDialect {}, sql)
        .tokenize_with_location()
        .map_err(|e| AppError::unsupported(format!("Cannot read SQL object definition: {e}")))?;
    let significant: Vec<_> = tokens
        .iter()
        .filter(|t| !matches!(t.token, Token::Whitespace(_)))
        .collect();
    let lines: Vec<_> = sql
        .split_inclusive('\n')
        .scan(0, |offset, line| {
            let start = *offset;
            *offset += line.len();
            Some((start, line))
        })
        .collect();
    let offset = |loc: Location| {
        let (start, line) = lines[loc.line as usize - 1];
        start
            + line
                .char_indices()
                .nth(loc.column as usize - 1)
                .map_or(line.len(), |(i, _)| i)
    };
    let mut references = BTreeSet::new();
    let mut result = String::new();
    let mut copied = 0;
    for (i, parts) in significant.windows(3).enumerate() {
        if let (Token::Word(db), Token::Period, Token::Word(relation)) =
            (&parts[0].token, &parts[1].token, &parts[2].token)
        {
            let relation_position = names_a_relation(&significant, i);
            let qualified_column = significant
                .get(i + 3)
                .is_some_and(|t| t.token == Token::Period)
                && i.checked_sub(1)
                    .is_none_or(|j| significant[j].token != Token::Period);
            if db.value == schema && (relation_position || qualified_column) {
                let start = offset(parts[0].span.start);
                if start >= copied {
                    result.push_str(&sql[copied..start]);
                    copied = offset(parts[2].span.start);
                    references.insert(relation.value.clone());
                }
            }
        }
    }
    result.push_str(&sql[copied..]);
    Ok((result, references))
}

#[cfg(test)]
mod tests {
    use super::localize_identifiers;

    #[test]
    fn localizes_every_relation_position_but_not_aliases_or_strings() {
        for (sql, expected) in [
            ("SELECT * FROM db.a, db.b", "SELECT * FROM a, b"),
            (
                "SELECT * FROM db.a JOIN db.c ON a.id = c.id, db.b",
                "SELECT * FROM a JOIN c ON a.id = c.id, b",
            ),
            (
                "SELECT * FROM db.a STRAIGHT_JOIN db.b",
                "SELECT * FROM a STRAIGHT_JOIN b",
            ),
            (
                "DELETE db.a, db.b FROM db.a JOIN db.b",
                "DELETE a, b FROM a JOIN b",
            ),
            ("UPDATE db.a, db.b SET a.x = 1", "UPDATE a, b SET a.x = 1"),
            ("UPDATE IGNORE db.a SET x = 1", "UPDATE IGNORE a SET x = 1"),
            (
                "SELECT db.id, db.name FROM t db WHERE db.id = 'db.a'",
                "SELECT db.id, db.name FROM t db WHERE db.id = 'db.a'",
            ),
            (
                "INSERT INTO db.a SELECT * FROM t db ON DUPLICATE KEY UPDATE x = db.x, y = db.y",
                "INSERT INTO a SELECT * FROM t db ON DUPLICATE KEY UPDATE x = db.x, y = db.y",
            ),
        ] {
            assert_eq!(localize_identifiers(sql, "db").unwrap().0, expected);
        }
        let (_, refs) = localize_identifiers("SELECT * FROM db.a, db.b", "db").unwrap();
        assert_eq!(refs.into_iter().collect::<Vec<_>>(), ["a", "b"]);
    }
}
