import { describe, it, expect } from 'vitest';
import {
  firstVerb,
  isWriteStatement,
  containsDdlStatement,
  splitSqlStatements,
  stripLeadingComments,
  csvCell,
  rowsToCsv,
  buildCreateTableSql,
  qi,
  sqlLiteral,
  buildInsertSql,
  sanitizeFkAction,
  buildAddFkSql,
  FK_ACTIONS,
  type ColumnDef,
} from './sql';

function col(partial: Partial<ColumnDef>): ColumnDef {
  return {
    name: '',
    dataType: 'TEXT',
    isPrimaryKey: false,
    isNotNull: false,
    isUnique: false,
    autoIncrement: false,
    defaultValue: '',
    ...partial,
  };
}

describe('firstVerb', () => {
  it('detects basic verbs case-insensitively', () => {
    expect(firstVerb('SELECT * FROM t')).toBe('SELECT');
    expect(firstVerb('  insert into t values (1)')).toBe('INSERT');
    expect(firstVerb('UPDATE t SET x=1')).toBe('UPDATE');
    expect(firstVerb('delete from t')).toBe('DELETE');
    expect(firstVerb('pragma table_info(t)')).toBe('PRAGMA');
    expect(firstVerb('WITH x AS (SELECT 1) SELECT * FROM x')).toBe('WITH');
  });

  it('skips leading comments including MySQL # and PostgreSQL nested block comments', () => {
    expect(firstVerb('-- a comment\nSELECT 1')).toBe('SELECT');
    expect(firstVerb('/* block */ UPDATE t SET x=1')).toBe('UPDATE');
    expect(firstVerb('/* multi\nline */\n\n DROP TABLE t')).toBe('DROP');
    expect(firstVerb('-- c1\n-- c2\nINSERT INTO t VALUES (1)')).toBe('INSERT');
    expect(firstVerb('# mysql comment\nDELETE FROM t', 'mysql')).toBe('DELETE');
    expect(firstVerb('/* outer /* inner */ still comment */ CREATE TABLE x (id INT)', 'postgres')).toBe('CREATE');
  });

  it('handles edge cases', () => {
    expect(firstVerb('')).toBe('OTHER');
    expect(firstVerb('   ')).toBe('OTHER');
    expect(firstVerb('-- only a comment')).toBe('OTHER');
    expect(firstVerb('123 not sql')).toBe('OTHER');
    expect(stripLeadingComments('/* unclosed')).toBe('');
  });
});

describe('splitSqlStatements', () => {
  it('splits multi-statement scripts while ignoring semicolons inside quotes and comments', () => {
    const stmts = splitSqlStatements(
      "SELECT 'a;b'; -- comment ; here\n/* block ; */ INSERT INTO t VALUES ('x''y;z');",
    );
    expect(stmts).toEqual([
      "SELECT 'a;b'",
      "-- comment ; here\n/* block ; */ INSERT INTO t VALUES ('x''y;z')",
    ]);
  });

  it('respects MySQL backslash escapes and # comments', () => {
    const stmts = splitSqlStatements(
      "INSERT INTO `t` VALUES ('foo\\';bar', 'a\\\\'); # trailing ; comment\nSELECT 1;",
      'mysql',
    );
    expect(stmts).toEqual([
      "INSERT INTO `t` VALUES ('foo\\';bar', 'a\\\\')",
      "# trailing ; comment\nSELECT 1",
    ]);
  });

  it('respects PostgreSQL dollar-quoted strings and nested block comments', () => {
    const stmts = splitSqlStatements(
      'CREATE FUNCTION f() RETURNS void AS $fn$ BEGIN PERFORM 1; END; $fn$ LANGUAGE plpgsql; /* a /* ; */ b */ SELECT 2;',
      'postgres',
    );
    expect(stmts).toEqual([
      'CREATE FUNCTION f() RETURNS void AS $fn$ BEGIN PERFORM 1; END; $fn$ LANGUAGE plpgsql',
      '/* a /* ; */ b */ SELECT 2',
    ]);
  });

  it('omits trailing comment-only chunks', () => {
    expect(splitSqlStatements('SELECT 1; -- done')).toEqual(['SELECT 1']);
  });
});

describe('isWriteStatement & containsDdlStatement', () => {
  it('flags writes and DDL', () => {
    expect(isWriteStatement('UPDATE t SET x=1')).toBe(true);
    expect(isWriteStatement('INSERT INTO t VALUES (1)')).toBe(true);
    expect(isWriteStatement('DELETE FROM t')).toBe(true);
    expect(isWriteStatement('DROP TABLE t')).toBe(true);
    expect(isWriteStatement('CREATE TABLE x (id INT)')).toBe(true);
    expect(isWriteStatement('ALTER TABLE t ADD c INT')).toBe(true);
  });

  it('flags writes hidden behind comments or in later statements', () => {
    expect(isWriteStatement('-- safe\nDELETE FROM t')).toBe(true);
    expect(isWriteStatement('/* ok */ DROP TABLE x')).toBe(true);
    expect(isWriteStatement('SELECT 1; DELETE FROM t')).toBe(true);
  });

  it('detects DDL in multi-statement scripts', () => {
    expect(containsDdlStatement('SELECT 1; CREATE TABLE foo (id INT);')).toBe(true);
    expect(containsDdlStatement('SELECT 1; SELECT 2;')).toBe(false);
  });

  it('allows read-only statements and treats WITH conservatively as a potential write', () => {
    expect(isWriteStatement('SELECT 1')).toBe(false);
    expect(isWriteStatement('PRAGMA table_info(t)')).toBe(false);
    expect(isWriteStatement('EXPLAIN QUERY PLAN SELECT 1')).toBe(false);
    expect(isWriteStatement('-- note\nSELECT 2')).toBe(false);
    expect(isWriteStatement('WITH x AS (SELECT 1) DELETE FROM t')).toBe(true);
    expect(isWriteStatement('WITH d AS (UPDATE t SET a = 1 RETURNING *) SELECT * FROM d')).toBe(true);
  });
});

describe('csvCell', () => {
  it('quotes cells containing commas, quotes, newlines', () => {
    expect(csvCell('plain')).toBe('plain');
    expect(csvCell('a,b')).toBe('"a,b"');
    expect(csvCell('say "hi"')).toBe('"say ""hi"""');
    expect(csvCell('line1\nline2')).toBe('"line1\nline2"');
    expect(csvCell('a\rb')).toBe('"a\rb"');
    expect(csvCell(null)).toBe('');
    expect(csvCell(undefined)).toBe('');
    expect(csvCell(42)).toBe('42');
    expect(csvCell({ a: 1 })).toBe('"{""a"":1}"');
  });
});

describe('rowsToCsv', () => {
  it('renders header + rows', () => {
    const csv = rowsToCsv(['id', 'name'], [
      [1, 'Alice'],
      [2, 'Bob, Jr.'],
      [3, null],
    ]);
    expect(csv).toBe('id,name\n1,Alice\n2,"Bob, Jr."\n3,');
  });
});

describe('qi', () => {
  it('quotes and escapes identifiers per dialect', () => {
    expect(qi('users')).toBe('"users"');
    expect(qi('we"ird')).toBe('"we""ird"');
    expect(qi('users', 'mysql')).toBe('`users`');
    expect(qi('we`ird', 'mysql')).toBe('`we``ird`');
    expect(qi('users', 'postgres')).toBe('"users"');
  });
});

describe('buildCreateTableSql', () => {
  it('builds a simple table for SQLite', () => {
    const sql = buildCreateTableSql('users', [
      col({ name: 'id', dataType: 'INTEGER', isPrimaryKey: true, autoIncrement: true }),
      col({ name: 'name', isNotNull: true }),
      col({ name: 'email', isUnique: true }),
    ]);
    expect(sql).toBe(
      'CREATE TABLE "users" (\n' +
        '  "id" INTEGER PRIMARY KEY AUTOINCREMENT,\n' +
        '  "name" TEXT NOT NULL,\n' +
        '  "email" TEXT UNIQUE\n' +
        ');'
    );
  });

  it('builds dialect-appropriate DDL for MySQL and PostgreSQL', () => {
    const mysqlSql = buildCreateTableSql(
      'users',
      [col({ name: 'id', dataType: 'INTEGER', isPrimaryKey: true, autoIncrement: true })],
      'mysql',
    );
    expect(mysqlSql).toBe('CREATE TABLE `users` (\n  `id` INTEGER PRIMARY KEY AUTO_INCREMENT\n);');

    const pgSql = buildCreateTableSql(
      'users',
      [col({ name: 'id', dataType: 'INTEGER', isPrimaryKey: true, autoIncrement: true })],
      'postgres',
    );
    expect(pgSql).toBe(
      'CREATE TABLE "users" (\n  "id" INTEGER GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY\n);',
    );
  });

  it('AUTOINCREMENT only applies to INTEGER PKs', () => {
    const sql = buildCreateTableSql('t', [
      col({ name: 'id', dataType: 'TEXT', isPrimaryKey: true, autoIncrement: true }),
    ]);
    expect(sql).not.toContain('AUTOINCREMENT');
  });

  it('auto-quotes plain defaults, keeps raw literals', () => {
    const sql = buildCreateTableSql('t', [
      col({ name: 'role', defaultValue: 'user' }),
      col({ name: 'n', dataType: 'INTEGER', defaultValue: '0' }),
      col({ name: 'ts', dataType: 'DATETIME', defaultValue: 'CURRENT_TIMESTAMP' }),
      col({ name: 'note', defaultValue: "it's" }),
    ]);
    expect(sql).toContain(`DEFAULT 'user'`);
    expect(sql).toContain('DEFAULT 0');
    expect(sql).toContain('DEFAULT CURRENT_TIMESTAMP');
    expect(sql).toContain(`DEFAULT 'it''s'`);
  });

  it('emits table-level PK for composite keys', () => {
    const sql = buildCreateTableSql('links', [
      col({ name: 'a', dataType: 'INTEGER', isPrimaryKey: true }),
      col({ name: 'b', dataType: 'INTEGER', isPrimaryKey: true }),
      col({ name: 'v' }),
    ]);
    expect(sql).toContain('PRIMARY KEY ("a", "b")');
    expect(sql).not.toContain('"a" INTEGER PRIMARY KEY');
  });

  it('skips blank column names and validates input', () => {
    expect(() => buildCreateTableSql('', [col({ name: 'x' })])).toThrow();
    expect(() => buildCreateTableSql('t', [col({ name: '' })])).toThrow();
    expect(() => buildCreateTableSql('t', [col({ name: 'bad name!' })])).toThrow(/Invalid column/);
    const sql = buildCreateTableSql('t', [col({ name: '' }), col({ name: 'ok' })]);
    expect(sql).toContain('"ok" TEXT');
  });
});

describe('sqlLiteral', () => {
  it('renders JS values as SQL literals', () => {
    expect(sqlLiteral(null)).toBe('NULL');
    expect(sqlLiteral(undefined)).toBe('NULL');
    expect(sqlLiteral(42)).toBe('42');
    expect(sqlLiteral(1.5)).toBe('1.5');
    expect(sqlLiteral(Number.NaN)).toBe('NULL');
    expect(sqlLiteral(true)).toBe('1');
    expect(sqlLiteral(false)).toBe('0');
    expect(sqlLiteral(true, 'postgres')).toBe('TRUE');
    expect(sqlLiteral(false, 'postgres')).toBe('FALSE');
    expect(sqlLiteral("it's")).toBe("'it''s'");
    expect(sqlLiteral("a\\b'c", 'sqlite')).toBe("'a\\b''c'");
    expect(sqlLiteral("a\\b'c", 'mysql')).toBe("'a\\\\b''c'");
    expect(sqlLiteral({ a: 1 })).toBe('\'{"a":1}\'');
  });
});

describe('buildInsertSql', () => {
  it('builds INSERT statements from row objects per dialect', () => {
    const sql = buildInsertSql('users', { id: 1, name: 'Al', email: null });
    expect(sql).toBe('INSERT INTO "users" ("id", "name", "email") VALUES (1, \'Al\', NULL);');

    const mysqlSql = buildInsertSql('users', { id: 1, path: "C:\\tmp\\o'neil" }, 'mysql');
    expect(mysqlSql).toBe("INSERT INTO `users` (`id`, `path`) VALUES (1, 'C:\\\\tmp\\\\o''neil');");
  });

  it('emits unquoted numeric literals for big-integer/decimal strings on numeric columns while keeping text quoted', () => {
    const sql = buildInsertSql(
      'events',
      { id: '9007199254740993', amount: '12345.67', code: '9007199254740993' },
      'postgres',
      { id: 'BIGINT', amount: 'NUMERIC(10,2)', code: 'TEXT' },
    );
    expect(sql).toBe(
      'INSERT INTO "events" ("id", "amount", "code") VALUES (9007199254740993, 12345.67, \'9007199254740993\');',
    );
  });
});

describe('foreign key helpers (visual relations)', () => {
  it('whitelists referential actions', () => {
    expect(sanitizeFkAction('cascade')).toBe('CASCADE');
    expect(sanitizeFkAction('SET NULL')).toBe('SET NULL');
    expect(sanitizeFkAction('bogus; DROP TABLE x')).toBe('NO ACTION');
    expect(sanitizeFkAction('')).toBe('NO ACTION');
  });

  it('builds ADD CONSTRAINT ... FOREIGN KEY statements per dialect', () => {
    const sql = buildAddFkSql('fk_orders_user', 'orders', 'user_id', 'users', 'id', 'CASCADE', 'NO ACTION');
    expect(sql).toBe(
      'ALTER TABLE "orders" ADD CONSTRAINT "fk_orders_user" FOREIGN KEY ("user_id") REFERENCES "users"("id") ON DELETE CASCADE ON UPDATE NO ACTION;'
    );

    const mysqlSql = buildAddFkSql('fk_orders_user', 'orders', 'user_id', 'users', 'id', 'CASCADE', 'NO ACTION', 'mysql');
    expect(mysqlSql).toBe(
      'ALTER TABLE `orders` ADD CONSTRAINT `fk_orders_user` FOREIGN KEY (`user_id`) REFERENCES `users`(`id`) ON DELETE CASCADE ON UPDATE NO ACTION;'
    );
  });

  it('escapes identifiers and sanitizes injected actions', () => {
    const sql = buildAddFkSql('fk"x', 't', 'c', 'r', 'rc', 'evil', 'RESTRICT');
    expect(sql).toContain('"fk""x"');
    expect(sql).toContain('ON DELETE NO ACTION ON UPDATE RESTRICT');
    expect(FK_ACTIONS).toHaveLength(5);
  });
});
