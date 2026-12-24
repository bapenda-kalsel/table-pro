import type { DatabaseDriverType } from '$lib/types';

export const READ_ONLY_VERBS = ['SELECT', 'PRAGMA', 'EXPLAIN', 'VALUES'] as const;
const DDL_VERBS = new Set(['CREATE', 'DROP', 'ALTER', 'TRUNCATE', 'RENAME']);

/**
 * Strip leading `--` line comments (and MySQL `#` comments) and `/* *\/` block
 * comments (nested in PostgreSQL) so the real statement verb is what follows them.
 */
export function stripLeadingComments(
  sql: string,
  dialect: DatabaseDriverType = 'sqlite',
): string {
  let s = sql.trimStart();
  for (;;) {
    if (s.startsWith('--') || (dialect === 'mysql' && s.startsWith('#'))) {
      const nl = s.indexOf('\n');
      if (nl === -1) return '';
      s = s.slice(nl + 1).trimStart();
    } else if (s.startsWith('/*')) {
      // MySQL executable conditional comments `/*!50000 ... */` contain SQL.
      if (dialect === 'mysql' && s.startsWith('/*!')) return s;
      if (dialect === 'postgres') {
        let depth = 1;
        let i = 2;
        while (i < s.length && depth > 0) {
          if (s[i] === '/' && s[i + 1] === '*') {
            depth++;
            i += 2;
          } else if (s[i] === '*' && s[i + 1] === '/') {
            depth--;
            i += 2;
          } else {
            i++;
          }
        }
        if (depth > 0) return '';
        s = s.slice(i).trimStart();
      } else {
        const end = s.indexOf('*/', 2);
        if (end === -1) return '';
        s = s.slice(end + 2).trimStart();
      }
    } else {
      return s;
    }
  }
}

/** The leading SQL verb (uppercase) of a statement, e.g. "select ..." -> "SELECT". */
export function firstVerb(text: string, dialect: DatabaseDriverType = 'sqlite'): string {
  const m = stripLeadingComments(text, dialect).match(/^[a-zA-Z]+/);
  return m ? m[0].toUpperCase() : 'OTHER';
}

/** True when the statement can mutate data or schema (i.e. not read-only). */
export function isWriteStatement(text: string, dialect: DatabaseDriverType = 'sqlite'): boolean {
  const stmts = splitSqlStatements(text, dialect);
  if (stmts.length === 0) return false;
  return stmts.some((s) => !(READ_ONLY_VERBS as readonly string[]).includes(firstVerb(s, dialect)));
}

/** True when any statement in the SQL script is a schema-changing DDL statement. */
export function containsDdlStatement(
  text: string,
  dialect: DatabaseDriverType = 'sqlite',
): boolean {
  return splitSqlStatements(text, dialect).some((s) => DDL_VERBS.has(firstVerb(s, dialect)));
}

/**
 * Split a SQL script into individual statements, respecting per-dialect quoting
 * (`'...'`, `"..."`, `` `...` ``, MySQL backslash escapes, PostgreSQL `$tag$...$tag$`)
 * and comments (`--`, MySQL `#`, `/* ... *\/` nested in PostgreSQL).
 */
export function splitSqlStatements(
  sql: string,
  dialect: DatabaseDriverType = 'sqlite',
): string[] {
  const statements: string[] = [];
  let start = 0;
  let i = 0;
  const n = sql.length;

  const pushSlice = (end: number) => {
    const chunk = sql.slice(start, end).trim();
    if (chunk && stripLeadingComments(chunk, dialect) !== '') {
      statements.push(chunk);
    }
  };

  while (i < n) {
    const ch = sql[i];
    const next = i + 1 < n ? sql[i + 1] : '';

    // Line comment: `--` (all dialects) or `#` (MySQL)
    if ((ch === '-' && next === '-') || (dialect === 'mysql' && ch === '#')) {
      const nl = sql.indexOf('\n', i + (ch === '-' ? 2 : 1));
      if (nl === -1) {
        i = n;
      } else {
        i = nl + 1;
      }
      continue;
    }

    // Block comment `/* ... */` (nested in PostgreSQL)
    if (ch === '/' && next === '*') {
      if (dialect === 'postgres') {
        let depth = 1;
        i += 2;
        while (i < n && depth > 0) {
          if (sql[i] === '/' && sql[i + 1] === '*') {
            depth++;
            i += 2;
          } else if (sql[i] === '*' && sql[i + 1] === '/') {
            depth--;
            i += 2;
          } else {
            i++;
          }
        }
      } else {
        const end = sql.indexOf('*/', i + 2);
        i = end === -1 ? n : end + 2;
      }
      continue;
    }

    // Single-quoted string literal
    if (ch === "'") {
      i++;
      while (i < n) {
        if (dialect === 'mysql' && sql[i] === '\\' && i + 1 < n) {
          i += 2;
          continue;
        }
        if (sql[i] === "'") {
          if (sql[i + 1] === "'") {
            i += 2;
            continue;
          }
          i++;
          break;
        }
        i++;
      }
      continue;
    }

    // Double-quoted identifier (or string in MySQL non-ANSI mode)
    if (ch === '"') {
      i++;
      while (i < n) {
        if (dialect === 'mysql' && sql[i] === '\\' && i + 1 < n) {
          i += 2;
          continue;
        }
        if (sql[i] === '"') {
          if (sql[i + 1] === '"') {
            i += 2;
            continue;
          }
          i++;
          break;
        }
        i++;
      }
      continue;
    }

    // Backtick-quoted identifier
    if (ch === '`') {
      i++;
      while (i < n) {
        if (sql[i] === '`') {
          if (sql[i + 1] === '`') {
            i += 2;
            continue;
          }
          i++;
          break;
        }
        i++;
      }
      continue;
    }

    // PostgreSQL dollar-quoted string (`$$...$$` or `$tag$...$tag$`)
    if (dialect === 'postgres' && ch === '$') {
      const m = sql.slice(i).match(/^\$([A-Za-z_][A-Za-z0-9_]*)?\$/);
      if (m) {
        const tag = m[0];
        const end = sql.indexOf(tag, i + tag.length);
        i = end === -1 ? n : end + tag.length;
        continue;
      }
    }

    if (ch === ';') {
      pushSlice(i);
      i++;
      start = i;
      continue;
    }

    i++;
  }

  pushSlice(n);
  return statements;
}

/** Escape a single cell for CSV output per RFC 4180. */
export function csvCell(v: unknown): string {
  if (v === null || v === undefined) return '';
  const s = typeof v === 'object' ? JSON.stringify(v) : String(v);
  return /[",\n\r]/.test(s) ? `"${s.replace(/"/g, '""')}"` : s;
}

/** Render a query result as a CSV document (header row + data rows). */
export function rowsToCsv(columns: string[], rows: unknown[][]): string {
  const lines = [columns.map(csvCell).join(',')];
  for (const row of rows) {
    lines.push(row.map(csvCell).join(','));
  }
  return lines.join('\n');
}

/** Quote a SQL identifier per dialect (`"x"` ANSI/SQLite/Postgres, `` `x` `` MySQL). */
export function qi(ident: string, dialect: DatabaseDriverType = 'sqlite'): string {
  if (dialect === 'mysql') {
    return `\`${ident.replace(/`/g, '``')}\``;
  }
  return `"${ident.replace(/"/g, '""')}"`;
}

/** Render a JS value as a SQL literal per dialect (escapes backslashes for MySQL). */
export function sqlLiteral(v: unknown, dialect: DatabaseDriverType = 'sqlite'): string {
  if (v === null || v === undefined) return 'NULL';
  if (typeof v === 'number') return Number.isFinite(v) ? String(v) : 'NULL';
  if (typeof v === 'boolean') {
    if (dialect === 'postgres') return v ? 'TRUE' : 'FALSE';
    return v ? '1' : '0';
  }
  const raw = typeof v === 'string' ? v : JSON.stringify(v);
  if (dialect === 'mysql') {
    return `'${raw.replace(/\\/g, '\\\\').replace(/'/g, "''")}'`;
  }
  return `'${raw.replace(/'/g, "''")}'`;
}

function isNumericSqlType(dataType?: string): boolean {
  if (!dataType) return false;
  const base = dataType.trim().toUpperCase().replace(/\(.*\)/, '').trim();
  return (
    base === 'INT' ||
    base === 'INTEGER' ||
    base === 'INT2' ||
    base === 'INT4' ||
    base === 'INT8' ||
    base === 'SMALLINT' ||
    base === 'MEDIUMINT' ||
    base === 'BIGINT' ||
    base === 'TINYINT' ||
    base === 'SERIAL' ||
    base === 'BIGSERIAL' ||
    base === 'SMALLSERIAL' ||
    base === 'YEAR' ||
    base === 'REAL' ||
    base === 'FLOAT' ||
    base === 'FLOAT4' ||
    base === 'FLOAT8' ||
    base === 'DOUBLE' ||
    base === 'DOUBLE PRECISION' ||
    base === 'DECIMAL' ||
    base === 'NUMERIC' ||
    base === 'NEWDECIMAL' ||
    base.startsWith('INT ') ||
    base.startsWith('BIGINT ') ||
    base.startsWith('SMALLINT ') ||
    base.startsWith('MEDIUMINT ') ||
    base.startsWith('TINYINT ') ||
    base.startsWith('FLOAT ') ||
    base.startsWith('DOUBLE ')
  );
}

/** Build an INSERT statement for a row object. */
export function buildInsertSql(
  table: string,
  row: Record<string, unknown>,
  dialect: DatabaseDriverType = 'sqlite',
  columnTypes?: Record<string, string>,
): string {
  const keys = Object.keys(row);
  const cols = keys.map((k) => qi(k, dialect)).join(', ');
  const vals = keys
    .map((k) => {
      const v = row[k];
      if (
        typeof v === 'string' &&
        columnTypes &&
        isNumericSqlType(columnTypes[k]) &&
        /^-?\d+(\.\d+)?$/.test(v.trim())
      ) {
        return v.trim();
      }
      return sqlLiteral(v, dialect);
    })
    .join(', ');
  return `INSERT INTO ${qi(table, dialect)} (${cols}) VALUES (${vals});`;
}

/** Referential actions allowed in a FOREIGN KEY clause. */
export const FK_ACTIONS = ['NO ACTION', 'RESTRICT', 'CASCADE', 'SET NULL', 'SET DEFAULT'] as const;
export type FkAction = (typeof FK_ACTIONS)[number];

/** Whitelist a referential action; unknown values collapse to NO ACTION. */
export function sanitizeFkAction(a: string): FkAction {
  const up = a.trim().toUpperCase();
  return (FK_ACTIONS as readonly string[]).includes(up) ? (up as FkAction) : 'NO ACTION';
}

/** Preview matching the backend's `common::add_fk_sql` per dialect. */
export function buildAddFkSql(
  constraintName: string,
  table: string,
  column: string,
  refTable: string,
  refColumn: string,
  onDelete: string,
  onUpdate: string,
  dialect: DatabaseDriverType = 'sqlite',
): string {
  return `ALTER TABLE ${qi(table, dialect)} ADD CONSTRAINT ${qi(constraintName, dialect)} FOREIGN KEY (${qi(column, dialect)}) REFERENCES ${qi(refTable, dialect)}(${qi(refColumn, dialect)}) ON DELETE ${sanitizeFkAction(onDelete)} ON UPDATE ${sanitizeFkAction(onUpdate)};`;
}

export interface ColumnDef {
  name: string;
  dataType: string;
  isPrimaryKey: boolean;
  isNotNull: boolean;
  isUnique: boolean;
  autoIncrement: boolean;
  defaultValue: string; // raw SQL literal/expression; '' means no default
}

/** Column types offered by the visual table designer. */
export const SQLITE_TYPES = [
  'INTEGER', 'TEXT', 'REAL', 'BLOB', 'NUMERIC', 'BOOLEAN', 'DATETIME', 'JSON',
] as const;

function isRawSqlLiteral(v: string): boolean {
  const t = v.trim();
  if (t === '') return false;
  // numbers, quoted strings, parenthesized exprs, function calls, keywords
  if (/^-?\d+(\.\d+)?$/.test(t)) return true;
  if (/^'.*'$/.test(t)) return true;
  if (/^\(.*\)$/.test(t)) return true;
  if (/^[a-zA-Z_]+\(.*\)$/.test(t)) return true;
  return ['NULL', 'TRUE', 'FALSE', 'CURRENT_TIMESTAMP', 'CURRENT_DATE', 'CURRENT_TIME'].includes(
    t.toUpperCase()
  );
}

/**
 * Build a CREATE TABLE statement from the designer's column list.
 * Emits dialect-appropriate identifier quoting and auto-increment clauses.
 */
export function buildCreateTableSql(
  table: string,
  cols: ColumnDef[],
  dialect: DatabaseDriverType = 'sqlite',
): string {
  if (!table.trim()) throw new Error('Table name is required');
  const valid = cols.filter((c) => c.name.trim() !== '');
  if (valid.length === 0) throw new Error('At least one column is required');
  for (const c of valid) {
    if (!/^[a-zA-Z_][a-zA-Z0-9_]*$/.test(c.name.trim())) {
      throw new Error(`Invalid column name "${c.name}"`);
    }
  }

  const formatDefault = (raw: string) => {
    const d = raw.trim();
    return `DEFAULT ${isRawSqlLiteral(d) ? d : sqlLiteral(d, dialect)}`;
  };

  const pkCount = valid.filter((c) => c.isPrimaryKey).length;
  const lines = valid.map((c) => {
    const parts = [qi(c.name.trim(), dialect), c.dataType || 'TEXT'];
    if (c.isPrimaryKey) {
      if (c.autoIncrement && (c.dataType || '').toUpperCase() === 'INTEGER') {
        if (dialect === 'mysql') {
          parts.push('PRIMARY KEY', 'AUTO_INCREMENT');
        } else if (dialect === 'postgres') {
          parts.push('GENERATED BY DEFAULT AS IDENTITY', 'PRIMARY KEY');
        } else {
          parts.push('PRIMARY KEY', 'AUTOINCREMENT');
        }
      } else {
        parts.push('PRIMARY KEY');
      }
    }
    if (c.isNotNull && !c.isPrimaryKey) parts.push('NOT NULL');
    if (c.isUnique && !c.isPrimaryKey) parts.push('UNIQUE');
    if (c.defaultValue.trim() !== '') {
      parts.push(formatDefault(c.defaultValue));
    }
    return `  ${parts.join(' ')}`;
  });

  // Composite PK -> table-level constraint
  if (pkCount > 1) {
    const pkCols = valid.filter((c) => c.isPrimaryKey).map((c) => qi(c.name.trim(), dialect));
    const stripped = valid.map((c) => {
      const parts = [qi(c.name.trim(), dialect), c.dataType || 'TEXT'];
      if (c.isNotNull) parts.push('NOT NULL');
      if (c.isUnique) parts.push('UNIQUE');
      if (c.defaultValue.trim() !== '') {
        parts.push(formatDefault(c.defaultValue));
      }
      return `  ${parts.join(' ')}`;
    });
    stripped.push(`  PRIMARY KEY (${pkCols.join(', ')})`);
    return `CREATE TABLE ${qi(table.trim(), dialect)} (\n${stripped.join(',\n')}\n);`;
  }

  return `CREATE TABLE ${qi(table.trim(), dialect)} (\n${lines.join(',\n')}\n);`;
}
