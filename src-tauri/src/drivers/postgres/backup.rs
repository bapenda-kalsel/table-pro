use super::{qi, PostgresDriver};
use crate::drivers::common::{self, Dialect};
use crate::errors::{AppError, AppResult};
use sqlx::{PgConnection, Row};
use std::fmt::Write;

const WARNINGS: &str = "-- Scope: public-schema tables, sequences, enum/domain types, functions, triggers, indexes and views (materialized views are rebuilt from their definitions).\n-- Grants, owners, policies, comments, custom types other than enums/domains and non-public objects other than extensions are outside this backup.\n";

fn qualified(name: &str) -> String {
    format!("public.{}", qi(name))
}

fn statement(out: &mut String, sql: &str) {
    writeln!(out, "{};", sql.trim_end().trim_end_matches(';')).unwrap();
}

pub(super) async fn dump(
    driver: &PostgresDriver,
    selection: Option<(&str, Option<&str>)>,
) -> AppResult<(String, u64)> {
    let mut tx = driver.pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    sqlx::query("SET LOCAL search_path = pg_catalog, public")
        .execute(&mut *tx)
        .await?;
    let selected = selection.map(|(table, _)| table);
    let tables: Vec<(i64, String, String, bool)> = sqlx::query_as(
        "SELECT c.oid::bigint, c.relname::text, c.relkind::text, c.relpersistence = 'u'
         FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE n.nspname = 'public' AND c.relkind IN ('r','p','f','m','v')
           AND ($1::text IS NULL OR c.relname = $1)
           AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_class'::regclass
               AND d.objid = c.oid AND d.deptype = 'e')
         ORDER BY c.relname",
    )
    .bind(selected)
    .fetch_all(&mut *tx)
    .await?;
    if selected.is_some() && tables.is_empty() {
        return Err(AppError::not_found(
            "PostgreSQL export table not found in public schema",
        ));
    }
    if let Some((_, name, kind, _)) = tables
        .iter()
        .find(|(_, _, kind, _)| !matches!(kind.as_str(), "r" | "v" | "m"))
    {
        return Err(AppError::unsupported(format!(
            "PostgreSQL backup does not support relation {name} of kind {kind}"
        )));
    }
    let ids: Vec<i64> = tables
        .iter()
        .filter(|(_, _, kind, _)| kind == "r")
        .map(|(id, _, _, _)| *id)
        .collect();
    let inherited: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_inherits WHERE inhrelid::bigint = ANY($1) OR inhparent::bigint = ANY($1))")
        .bind(&ids)
        .fetch_one(&mut *tx)
        .await?;
    if inherited {
        return Err(AppError::unsupported(
            "PostgreSQL backup does not support inherited or partitioned tables",
        ));
    }
    let scope = if selected.is_some() {
        Some(ExportScope::load(&mut tx, &ids).await?)
    } else {
        None
    };
    let mut out = format!("-- TablePro backup\n{WARNINGS}");
    dump_extensions(
        &mut tx,
        &mut out,
        scope.as_ref().map(|s| s.extensions.as_slice()),
    )
    .await?;
    out.push_str(
        "BEGIN;\nSET LOCAL search_path = public, pg_catalog;\nSET LOCAL DateStyle = 'ISO, YMD';\n",
    );
    sqlx::query("SET LOCAL DateStyle = 'ISO, YMD'")
        .execute(&mut *tx)
        .await?;
    if selection.is_some() {
        out.push_str("-- Single-table export omits foreign keys, triggers and other tables.\n");
    }
    let (create_sequences, finish_sequences) = dump_sequences(
        &mut tx,
        selected,
        scope.as_ref().map(|s| s.relations.as_slice()),
    )
    .await?;
    out.push_str(&create_sequences);

    let (create_types, finish_domains) =
        dump_types(&mut tx, scope.as_ref().map(|s| s.types.as_slice())).await?;
    out.push_str(&create_types);

    // Deferring body checks allows dollar-quoted routine bodies to reference
    // tables defined later, while SQL-standard (BEGIN ATOMIC) and row-type
    // routines are staged after the relations they depend on.
    out.push_str("SET LOCAL check_function_bodies = off;\n");
    let (pre_table_funcs, post_table_funcs, post_view_funcs) =
        dump_functions(&mut tx, scope.as_ref().map(|s| s.functions.as_slice())).await?;
    for ddl in &pre_table_funcs {
        statement(&mut out, ddl);
    }
    out.push_str(&finish_domains);

    let mut row_count = 0;
    for (id, name, kind, unlogged) in &tables {
        if matches!(kind.as_str(), "v" | "m") {
            if selection.is_some() {
                return Err(AppError::unsupported(
                    "PostgreSQL SQL export requires a base table",
                ));
            }
            continue;
        }
        row_count += dump_table(
            &mut tx,
            &mut out,
            *id,
            name,
            *unlogged,
            selection.and_then(|(_, filter)| filter),
        )
        .await?;
    }

    let constraints: Vec<String> = sqlx::query_scalar(
        "SELECT format('ALTER TABLE %I.%I ADD CONSTRAINT %I %s', 'public', r.relname, c.conname, pg_get_constraintdef(c.oid))
         FROM pg_constraint c JOIN pg_class r ON r.oid = c.conrelid
         WHERE c.conrelid::bigint = ANY($1) AND c.contype IN ('p','u','c','x','f')
           AND ($2 OR c.contype <> 'f')
           AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_constraint'::regclass
               AND d.objid = c.oid AND d.deptype = 'e')
         ORDER BY (c.contype = 'f'), c.oid",
    )
    .bind(&ids)
    .bind(selection.is_none())
    .fetch_all(&mut *tx)
    .await?;
    // Unique indexes may be referenced by a foreign key. Emit all indexes
    // before any foreign keys, including indexes not backing constraints.
    dump_indexes(&mut tx, &mut out, &ids, true).await?;
    for ddl in constraints {
        statement(&mut out, &ddl);
    }
    for ddl in &post_table_funcs {
        statement(&mut out, ddl);
    }
    if selection.is_none() {
        dump_views_and_triggers(&mut tx, &mut out, &ids, &post_view_funcs).await?;
    }
    out.push_str(&finish_sequences);
    out.push_str("COMMIT;\n");
    tx.commit().await?;
    Ok((out, row_count))
}

#[derive(Default)]
struct ExportScope {
    extensions: Vec<i64>,
    types: Vec<i64>,
    relations: Vec<i64>,
    functions: Vec<i64>,
}

impl ExportScope {
    async fn load(conn: &mut PgConnection, table_ids: &[i64]) -> AppResult<Self> {
        // Defaults, indexes, and constraints are separate catalog objects,
        // so start the dependency walk from them as well as from the table.
        let objects: Vec<(String, i64)> = sqlx::query_as(
            "WITH RECURSIVE roots(classid, objid, objsubid) AS (
                SELECT 'pg_class'::regclass, t::oid, 0 FROM unnest($1::bigint[]) AS t
                UNION ALL SELECT 'pg_class'::regclass, attrelid, attnum::int FROM pg_attribute
                    WHERE attrelid::bigint = ANY($1) AND attnum > 0 AND NOT attisdropped
                UNION ALL SELECT 'pg_attrdef'::regclass, oid, 0 FROM pg_attrdef WHERE adrelid::bigint = ANY($1)
                UNION ALL SELECT 'pg_class'::regclass, indexrelid, 0 FROM pg_index WHERE indrelid::bigint = ANY($1)
                UNION ALL SELECT 'pg_constraint'::regclass, oid, 0 FROM pg_constraint
                    WHERE conrelid::bigint = ANY($1) AND contype <> 'f'
             ), edges(classid, objid, objsubid, refclassid, refobjid, refobjsubid) AS (
                SELECT classid::regclass, objid, objsubid, refclassid, refobjid, refobjsubid FROM pg_depend
                UNION ALL SELECT 'pg_type'::regclass, contypid, 0, 'pg_constraint'::regclass::oid, oid, 0
                    FROM pg_constraint WHERE contypid <> 0
             ), dependencies(classid, objid, objsubid) AS (
                SELECT * FROM roots
                UNION
                SELECT e.refclassid::regclass, e.refobjid, e.refobjsubid FROM edges e
                JOIN dependencies d USING (classid, objid, objsubid)
             )
             SELECT DISTINCT classid::text, objid::bigint FROM dependencies",
        )
        .bind(table_ids)
        .fetch_all(conn)
        .await?;
        let mut scope = Self::default();
        for (catalog, id) in objects {
            match catalog.as_str() {
                "pg_extension" => scope.extensions.push(id),
                "pg_type" => scope.types.push(id),
                "pg_class" => scope.relations.push(id),
                "pg_proc" => scope.functions.push(id),
                _ => {}
            }
        }
        Ok(scope)
    }
}

async fn dump_extensions(
    conn: &mut PgConnection,
    out: &mut String,
    scope: Option<&[i64]>,
) -> AppResult<()> {
    let extensions: Vec<(String, String, bool)> = sqlx::query_as(
        "WITH RECURSIVE prerequisites AS (
            SELECT e.oid AS child, e.oid AS ancestor, 0 AS depth FROM pg_extension e
            UNION
            SELECT p.child, d.refobjid, p.depth + 1 FROM prerequisites p JOIN pg_depend d
              ON d.classid = 'pg_extension'::regclass AND d.objid = p.ancestor
             AND d.refclassid = 'pg_extension'::regclass AND d.refobjid <> d.objid
         )
         SELECT e.extname::text, n.nspname::text, e.extconfig IS NOT NULL FROM pg_extension e
         JOIN pg_namespace n ON n.oid = e.extnamespace JOIN prerequisites p ON p.child = e.oid
         WHERE $1::bigint[] IS NULL OR e.oid::bigint = ANY($1)
         GROUP BY e.oid, n.nspname ORDER BY max(p.depth), e.extname",
    )
    .bind(scope)
    .fetch_all(conn)
    .await?;
    for (name, schema, has_config) in extensions {
        let schema_ident = qi(&schema);
        if !matches!(schema.as_str(), "public" | "pg_catalog") {
            writeln!(out, "CREATE SCHEMA IF NOT EXISTS {schema_ident};").unwrap();
        }
        let ident = qi(&name);
        if has_config {
            // A newline in an identifier must not end this SQL comment.
            writeln!(
                out,
                "-- WARNING: Extension {} configuration table data is outside this backup.",
                name.escape_default()
            )
            .unwrap();
        }
        writeln!(
            out,
            "CREATE EXTENSION IF NOT EXISTS {ident} WITH SCHEMA {schema_ident};"
        )
        .unwrap();
    }
    Ok(())
}

async fn dump_indexes(
    conn: &mut PgConnection,
    out: &mut String,
    ids: &[i64],
    exclude_constraints: bool,
) -> AppResult<()> {
    let indexes: Vec<String> = sqlx::query_scalar(
        "SELECT pg_get_indexdef(i.indexrelid)
         FROM pg_index i WHERE i.indrelid::bigint = ANY($1) AND i.indisvalid
           AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_class'::regclass
               AND d.objid = i.indexrelid AND d.deptype = 'e')
           AND (NOT $2 OR NOT EXISTS (SELECT 1 FROM pg_constraint c
                           WHERE c.conindid = i.indexrelid AND c.conrelid = i.indrelid
                             AND c.contype IN ('p','u','x')))
         ORDER BY i.indexrelid",
    )
    .bind(ids)
    .bind(exclude_constraints)
    .fetch_all(conn)
    .await?;
    for ddl in indexes {
        statement(out, &ddl);
    }
    Ok(())
}

async fn dump_types(conn: &mut PgConnection, scope: Option<&[i64]>) -> AppResult<(String, String)> {
    let rows: Vec<(String, Option<String>, Option<String>)> = sqlx::query_as(
        "WITH RECURSIVE eligible AS (
            SELECT t.* FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace
            WHERE n.nspname = 'public' AND t.typtype IN ('e','d')
              AND ($1::bigint[] IS NULL OR t.oid::bigint = ANY($1))
              AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_type'::regclass
                   AND d.objid = t.oid AND d.deptype = 'e')
         ), types AS (
            SELECT t.*, 0 AS depth FROM eligible t
            WHERE NOT EXISTS (
                SELECT 1 FROM eligible b
                WHERE (b.oid = t.typbasetype OR b.typarray = t.typbasetype) AND b.typtype = 'd'
            )
            UNION ALL
            SELECT t.*, b.depth + 1 FROM eligible t
            JOIN types b ON (b.oid = t.typbasetype OR b.typarray = t.typbasetype)
            WHERE t.typtype = 'd' AND b.typtype = 'd'
         )
         SELECT CASE WHEN t.typtype = 'e' THEN
            format('CREATE TYPE public.%I AS ENUM (%s)', t.typname,
                (SELECT string_agg(quote_literal(e.enumlabel), ', ' ORDER BY e.enumsortorder) FROM pg_enum e WHERE e.enumtypid = t.oid))
         ELSE format('CREATE DOMAIN public.%I AS %s%s%s', t.typname,
                format_type(t.typbasetype, t.typtypmod),
                COALESCE((SELECT format(' COLLATE %I.%I', n.nspname, c.collname) FROM pg_collation c
                  JOIN pg_namespace n ON n.oid = c.collnamespace
                  JOIN pg_type b ON b.oid = t.typbasetype
                  WHERE c.oid = t.typcollation AND t.typcollation <> b.typcollation), ''),
                CASE WHEN t.typnotnull THEN ' NOT NULL' ELSE '' END) END,
         CASE WHEN t.typtype = 'd' AND t.typdefault IS NOT NULL THEN
            format('ALTER DOMAIN public.%I SET DEFAULT %s', t.typname, t.typdefault) END,
         CASE WHEN t.typtype = 'd' THEN
            (SELECT string_agg(format('ALTER DOMAIN public.%I ADD CONSTRAINT %I %s;', t.typname, c.conname, pg_get_constraintdef(c.oid)), E'\\n' ORDER BY c.oid)
             FROM pg_constraint c WHERE c.contypid = t.oid) END
         FROM types t ORDER BY (t.typtype <> 'e'), t.depth, t.typname",
    )
    .bind(scope)
    .fetch_all(conn)
    .await?;
    let mut create = String::new();
    let mut finish = String::new();
    for (ddl, default_stmt, check_stmts) in rows {
        statement(&mut create, &ddl);
        if let Some(d) = default_stmt {
            statement(&mut finish, &d);
        }
        if let Some(c) = check_stmts {
            writeln!(finish, "{c}").unwrap();
        }
    }
    Ok((create, finish))
}

async fn dump_functions(
    conn: &mut PgConnection,
    scope: Option<&[i64]>,
) -> AppResult<(Vec<String>, Vec<String>, Vec<String>)> {
    let rows: Vec<(i32, String)> = sqlx::query_as(
        "WITH RECURSIVE funcs AS (
            SELECT p.oid
            FROM pg_proc p
            JOIN pg_namespace n ON n.oid = p.pronamespace
            WHERE n.nspname = 'public' AND p.prokind IN ('f','p','w')
              AND ($1::bigint[] IS NULL OR p.oid::bigint = ANY($1))
              AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_proc'::regclass
                  AND d.objid = p.oid AND d.deptype = 'e')
         ), rel_deps AS (
            SELECT f.oid AS func_oid, c.relkind
            FROM funcs f
            JOIN pg_depend d ON d.classid = 'pg_proc'::regclass AND d.objid = f.oid
                AND d.refclassid = 'pg_class'::regclass
            JOIN pg_class c ON c.oid = d.refobjid
            JOIN pg_namespace rn ON rn.oid = c.relnamespace
            WHERE rn.nspname = 'public' AND c.relkind IN ('r','p','f','v','m')
            UNION
            SELECT f.oid AS func_oid, c.relkind
            FROM funcs f
            JOIN pg_depend d ON d.classid = 'pg_proc'::regclass AND d.objid = f.oid
                AND d.refclassid = 'pg_type'::regclass
            JOIN pg_type t ON t.oid = d.refobjid
            LEFT JOIN pg_type elem ON elem.oid = t.typelem AND t.typelem <> 0
            JOIN pg_class c ON c.oid = COALESCE(NULLIF(t.typrelid, 0::oid), NULLIF(elem.typrelid, 0::oid))
            JOIN pg_namespace rn ON rn.oid = c.relnamespace
            WHERE rn.nspname = 'public' AND c.relkind IN ('r','p','f','v','m')
         ), func_edges AS (
            SELECT DISTINCT d.objid AS child, d.refobjid AS parent
            FROM pg_depend d
            WHERE d.classid = 'pg_proc'::regclass AND d.refclassid = 'pg_proc'::regclass
              AND d.objid IN (SELECT oid FROM funcs) AND d.refobjid IN (SELECT oid FROM funcs)
              AND d.objid <> d.refobjid
         ), func_ancestry(child, ancestor, depth, path) AS (
            SELECT oid, oid, 0, ARRAY[oid] FROM funcs
            UNION ALL
            SELECT a.child, e.parent, a.depth + 1, a.path || e.parent
            FROM func_ancestry a
            JOIN func_edges e ON e.child = a.ancestor
            WHERE NOT (e.parent = ANY(a.path))
         ), stage_per_func AS (
            SELECT f.oid,
                   COALESCE(MAX(CASE WHEN r.relkind IN ('v','m') THEN 2 WHEN r.relkind IS NOT NULL THEN 1 END), 0) AS direct_stage
            FROM funcs f
            LEFT JOIN rel_deps r ON r.func_oid = f.oid
            GROUP BY f.oid
         )
         SELECT MAX(sp.direct_stage)::int AS stage, pg_get_functiondef(f.oid) AS ddl
         FROM funcs f
         JOIN func_ancestry a ON a.child = f.oid
         JOIN stage_per_func sp ON sp.oid = a.ancestor
         GROUP BY f.oid
         ORDER BY stage, MAX(a.depth), f.oid",
    )
    .bind(scope)
    .fetch_all(conn)
    .await?;
    let mut pre_table = Vec::new();
    let mut post_table = Vec::new();
    let mut post_view = Vec::new();
    for (stage, ddl) in rows {
        match stage {
            0 => pre_table.push(ddl),
            1 => post_table.push(ddl),
            _ => post_view.push(ddl),
        }
    }
    Ok((pre_table, post_table, post_view))
}

async fn dump_sequences(
    conn: &mut PgConnection,
    selected: Option<&str>,
    scope: Option<&[i64]>,
) -> AppResult<(String, String)> {
    let sequences = sqlx::query(
        "SELECT s.relname::text AS name,
                format('AS %s INCREMENT BY %s MINVALUE %s MAXVALUE %s START WITH %s CACHE %s %s',
                   format_type(q.seqtypid, NULL), q.seqincrement, q.seqmin, q.seqmax, q.seqstart, q.seqcache,
                   CASE WHEN q.seqcycle THEN 'CYCLE' ELSE 'NO CYCLE' END) AS options,
                d.deptype::text AS ownership, r.relname::text AS owner_table, a.attname::text AS owner_column,
                rn.nspname::text AS owner_schema
         FROM pg_sequence q JOIN pg_class s ON s.oid = q.seqrelid
         JOIN pg_namespace n ON n.oid = s.relnamespace
         LEFT JOIN pg_depend d ON d.classid = 'pg_class'::regclass AND d.objid = s.oid
                AND d.refclassid = 'pg_class'::regclass AND d.refobjsubid > 0 AND d.deptype IN ('a','i')
         LEFT JOIN pg_class r ON r.oid = d.refobjid
         LEFT JOIN pg_namespace rn ON rn.oid = r.relnamespace
         LEFT JOIN pg_attribute a ON a.attrelid = r.oid AND a.attnum = d.refobjsubid
         WHERE n.nspname = 'public'
           AND ($1::text IS NULL OR (rn.nspname = 'public' AND r.relname = $1) OR s.oid::bigint = ANY($2))
           AND NOT EXISTS (SELECT 1 FROM pg_depend e WHERE e.classid = 'pg_class'::regclass
               AND e.objid = s.oid AND e.deptype = 'e')
         ORDER BY s.relname",
    )
    .bind(selected)
    .bind(scope)
    .fetch_all(&mut *conn)
    .await?;
    let mut create = String::new();
    let mut finish = String::new();
    for seq in sequences {
        let name = qualified(seq.try_get("name")?);
        let options: &str = seq.try_get("options")?;
        let ownership: Option<&str> = seq.try_get("ownership")?;
        let owner_schema: Option<&str> = seq.try_get("owner_schema")?;
        let owner_table: Option<&str> = seq.try_get("owner_table")?;
        let owner_column: Option<&str> = seq.try_get("owner_column")?;
        let owner_exported =
            selected.is_none_or(|name| owner_schema == Some("public") && owner_table == Some(name));
        // An exported identity column creates its own sequence. An
        // independently referenced sequence must be created explicitly.
        if ownership != Some("i") || !owner_exported {
            writeln!(create, "CREATE SEQUENCE {name} {options};").unwrap();
        }
        if let (true, Some("a"), Some(schema), Some(table), Some(column)) = (
            owner_exported,
            ownership,
            owner_schema,
            owner_table,
            owner_column,
        ) {
            if schema != "public" {
                return Err(AppError::unsupported(format!(
                    "Sequence {name} is owned by a table outside public"
                )));
            }
            writeln!(
                finish,
                "ALTER SEQUENCE {name} OWNED BY {}.{};",
                qualified(table),
                qi(column)
            )
            .unwrap();
        }
        let (last, called): (i64, bool) =
            sqlx::query_as(&format!("SELECT last_value, is_called FROM {name}"))
                .fetch_one(&mut *conn)
                .await?;
        writeln!(
            finish,
            "SELECT pg_catalog.setval('{}'::regclass, {last}, {called});",
            name.replace('\'', "''")
        )
        .unwrap();
    }
    Ok((create, finish))
}

async fn dump_table(
    conn: &mut PgConnection,
    out: &mut String,
    id: i64,
    name: &str,
    unlogged: bool,
    filter: Option<&str>,
) -> AppResult<u64> {
    let columns: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT a.attname::text, a.attgenerated::text, a.attidentity::text,
                format('%I %s%s%s%s', a.attname, format_type(a.atttypid, a.atttypmod),
                    COALESCE((SELECT format(' COLLATE %I.%I', n.nspname, c.collname)
                      FROM pg_collation c JOIN pg_namespace n ON n.oid = c.collnamespace
                      JOIN pg_type t ON t.oid = a.atttypid
                      WHERE c.oid = a.attcollation AND a.attcollation <> t.typcollation), ''),
                    CASE WHEN a.attidentity <> '' THEN
                      format(' GENERATED %s AS IDENTITY (%s)', CASE WHEN a.attidentity = 'a' THEN 'ALWAYS' ELSE 'BY DEFAULT' END,
                        (SELECT format('SEQUENCE NAME %I.%I INCREMENT BY %s MINVALUE %s MAXVALUE %s START WITH %s CACHE %s %s',
                             n.nspname, s.relname, q.seqincrement, q.seqmin, q.seqmax, q.seqstart, q.seqcache,
                             CASE WHEN q.seqcycle THEN 'CYCLE' ELSE 'NO CYCLE' END)
                         FROM pg_depend dep JOIN pg_sequence q ON q.seqrelid = dep.objid
                         JOIN pg_class s ON s.oid = q.seqrelid JOIN pg_namespace n ON n.oid = s.relnamespace
                         WHERE dep.classid = 'pg_class'::regclass AND dep.refclassid = 'pg_class'::regclass
                           AND dep.refobjid = a.attrelid AND dep.refobjsubid = a.attnum AND dep.deptype = 'i'))
                    WHEN a.attgenerated <> '' THEN format(' GENERATED ALWAYS AS (%s) %s',
                         pg_get_expr(d.adbin, d.adrelid), CASE WHEN a.attgenerated = 's' THEN 'STORED' ELSE 'VIRTUAL' END)
                    WHEN d.adbin IS NOT NULL THEN ' DEFAULT ' || pg_get_expr(d.adbin, d.adrelid)
                    ELSE '' END,
                    CASE WHEN a.attnotnull THEN ' NOT NULL' ELSE '' END)
         FROM pg_attribute a LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
         WHERE a.attrelid = $1::bigint::oid AND a.attnum > 0 AND NOT a.attisdropped
         ORDER BY a.attnum",
    )
    .bind(id)
    .fetch_all(&mut *conn)
    .await?;
    let table = qualified(name);
    let definitions = columns
        .iter()
        .map(|(_, _, _, ddl)| ddl.as_str())
        .collect::<Vec<_>>();
    let persistence = if unlogged { "UNLOGGED " } else { "" };
    writeln!(
        out,
        "CREATE {persistence}TABLE {table} (\n  {}\n);",
        definitions.join(",\n  ")
    )
    .unwrap();
    let fields = columns
        .iter()
        .filter(|(_, generated, _, _)| generated.is_empty())
        .map(|(name, _, _, _)| {
            let col = qi(name);
            format!("{col}::text AS {col}")
        })
        .collect::<Vec<_>>();
    if fields.is_empty() {
        return Err(AppError::unsupported(format!(
            "PostgreSQL backup cannot export table {table} without writable columns"
        )));
    }
    let mut select = format!("SELECT {} FROM ONLY {table}", fields.join(", "));
    if let Some(filter) = filter.filter(|s| !s.trim().is_empty()) {
        write!(select, " WHERE {filter}").unwrap();
    }
    let rows = sqlx::query(&select).fetch_all(conn).await?;
    let override_identity = columns.iter().any(|(_, _, identity, _)| identity == "a");
    out.push_str(&common::table_dump_with_override(
        Dialect::Ansi,
        &table,
        None,
        rows.iter().map(PostgresDriver::sql_row),
        override_identity,
    )?);
    Ok(rows.len() as u64)
}

async fn dump_views_and_triggers(
    conn: &mut PgConnection,
    out: &mut String,
    table_ids: &[i64],
    post_view_funcs: &[String],
) -> AppResult<()> {
    let views: Vec<(i64, String, bool)> = sqlx::query_as(
        "WITH RECURSIVE views AS (
            SELECT c.oid, c.relname, c.reloptions, c.relkind, c.relispopulated FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
            WHERE c.relkind IN ('v','m') AND n.nspname = 'public'
              AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_class'::regclass
                  AND d.objid = c.oid AND d.deptype = 'e')
         ), edges AS (
            SELECT DISTINCT r.ev_class AS child, d.refobjid AS parent
            FROM pg_rewrite r JOIN pg_depend d ON d.classid = 'pg_rewrite'::regclass
              AND d.objid = r.oid AND d.refclassid = 'pg_class'::regclass
            WHERE r.ev_class IN (SELECT oid FROM views) AND d.refobjid IN (SELECT oid FROM views)
              AND r.ev_class <> d.refobjid
         ), ancestry AS (
            SELECT oid AS child, oid AS ancestor, 0 AS depth FROM views
            UNION
            SELECT a.child, e.parent, a.depth + 1 FROM ancestry a JOIN edges e ON e.child = a.ancestor
         )
         SELECT v.oid::bigint, format('CREATE %sVIEW public.%I%s AS %s%s',
                  CASE WHEN v.relkind = 'm' THEN 'MATERIALIZED ' ELSE '' END, v.relname,
                  CASE WHEN v.reloptions IS NULL THEN '' ELSE format(' WITH (%s)', array_to_string(v.reloptions, ', ')) END,
                  rtrim(rtrim(pg_get_viewdef(v.oid)), ';'),
                  CASE WHEN v.relkind = 'v' THEN '' WHEN v.relispopulated THEN ' WITH DATA' ELSE ' WITH NO DATA' END),
                v.relkind = 'm'
         FROM views v JOIN ancestry a ON a.child = v.oid
         GROUP BY v.oid, v.relname, v.reloptions, v.relkind, v.relispopulated ORDER BY max(a.depth), v.relname",
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut materialized = Vec::new();
    for (id, ddl, is_materialized) in views {
        statement(out, &ddl);
        if is_materialized {
            materialized.push(id);
        }
    }
    dump_indexes(conn, out, &materialized, false).await?;
    for ddl in post_view_funcs {
        statement(out, ddl);
    }
    let triggers: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT pg_get_triggerdef(t.oid),
            CASE t.tgenabled
              WHEN 'D' THEN format('ALTER TABLE public.%I DISABLE TRIGGER %I', c.relname, t.tgname)
              WHEN 'A' THEN format('ALTER TABLE public.%I ENABLE ALWAYS TRIGGER %I', c.relname, t.tgname)
              WHEN 'R' THEN format('ALTER TABLE public.%I ENABLE REPLICA TRIGGER %I', c.relname, t.tgname)
            END
         FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid
         JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE NOT t.tgisinternal AND n.nspname = 'public'
           AND (c.oid::bigint = ANY($1) OR c.relkind = 'v')
           AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE
              (d.classid = 'pg_class'::regclass AND d.objid = c.oid
               OR d.classid = 'pg_trigger'::regclass AND d.objid = t.oid) AND d.deptype = 'e')
         ORDER BY t.oid",
    )
    .bind(table_ids)
    .fetch_all(conn)
    .await?;
    for (ddl, state) in triggers {
        statement(out, &ddl);
        if let Some(state) = state {
            statement(out, &state);
        }
    }
    Ok(())
}
