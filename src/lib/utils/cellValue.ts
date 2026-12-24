import type { TableColumnMetadata } from '$lib/types';

/** Order-insensitive JSON for comparing composite PKs and staged payloads. */
export function canonicalize(value: unknown): unknown {
  if (Array.isArray(value)) return value.map(canonicalize);
  if (value !== null && typeof value === 'object') {
    const obj = value as Record<string, unknown>;
    return Object.keys(obj)
      .sort()
      .reduce((acc: Record<string, unknown>, k) => {
        acc[k] = canonicalize(obj[k]);
        return acc;
      }, {});
  }
  return value;
}

export function canonicalJson(value: unknown): string {
  return JSON.stringify(canonicalize(value));
}

/**
 * Extract a complete, non-null primary-key map from a grid row.
 * Returns null if the table has no primary key, or if any PK column is missing
 * or NULL (for single or composite primary keys).
 */
export function extractPrimaryKey(
  row: unknown[],
  columns: string[],
  primaryKeys: string[],
): Record<string, unknown> | null {
  if (primaryKeys.length === 0) return null;
  const out: Record<string, unknown> = {};
  for (const pk of primaryKeys) {
    const idx = columns.indexOf(pk);
    if (idx === -1) return null;
    const val = row[idx];
    if (val === null || val === undefined) return null;
    out[pk] = val;
  }
  return out;
}

/** Format a cell value for read-only display (avoiding "[object Object]"). */
export function formatCellForDisplay(value: unknown): string {
  if (value === null || value === undefined) return 'NULL';
  if (typeof value === 'object') return JSON.stringify(value);
  return String(value);
}

/** Format a cell value as initial text for an inline edit input. */
export function formatCellForInput(value: unknown): string {
  if (value === null || value === undefined) return '';
  if (typeof value === 'object') return JSON.stringify(value);
  return String(value);
}

/** Compare two cell values for equality (so no-op edits are not staged). */
export function isSameCellValue(a: unknown, b: unknown): boolean {
  if (Object.is(a, b)) return true;
  if (a === null || b === null || a === undefined || b === undefined) return false;
  if (typeof a === 'object' && typeof b === 'object') {
    return canonicalJson(a) === canonicalJson(b);
  }
  return false;
}

function baseTypeName(dataType?: string): string {
  if (!dataType) return '';
  return dataType.trim().toUpperCase().replace(/\(.*\)/, '').trim();
}

function isIntegerType(base: string): boolean {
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
    base.startsWith('INT ') ||
    base.startsWith('BIGINT ') ||
    base.startsWith('SMALLINT ') ||
    base.startsWith('MEDIUMINT ') ||
    base.startsWith('TINYINT ')
  );
}

function isFloatType(base: string): boolean {
  return (
    base === 'REAL' ||
    base === 'FLOAT' ||
    base === 'FLOAT4' ||
    base === 'FLOAT8' ||
    base === 'DOUBLE' ||
    base === 'DOUBLE PRECISION' ||
    base.startsWith('FLOAT ') ||
    base.startsWith('DOUBLE ')
  );
}

function isBooleanType(base: string): boolean {
  return base === 'BOOL' || base === 'BOOLEAN';
}

export interface ParsedCellResult {
  value: unknown;
  error?: 'invalid_number' | 'invalid_boolean';
}

/**
 * Parse a text-input edit into a typed JSON scalar according to the column's
 * declared SQL type:
 * - Explicit `isNull = true` -> `null` (distinct from empty string `""`).
 * - Integer columns -> JS number ONLY within IEEE-754 safe integer bounds;
 *   big integers outside ±(2^53-1) stay canonical decimal strings so they are not rounded.
 * - Float/real columns -> finite JS number.
 * - Boolean columns -> true/false (or 1/0 when `originalValue` is numeric, e.g. SQLite/MySQL).
 * - Text, decimal/numeric, dates, UUID, JSON, unknown -> exact string.
 */
export function parseEditedCellValue(
  rawInput: string,
  column: Pick<TableColumnMetadata, 'data_type'> | undefined,
  isNull: boolean,
  originalValue?: unknown,
): ParsedCellResult {
  if (isNull) return { value: null };

  const base = baseTypeName(column?.data_type);
  const trimmed = rawInput.trim();

  if (isBooleanType(base)) {
    const low = trimmed.toLowerCase();
    const numericBool = typeof originalValue === 'number';
    if (low === 'true' || low === '1' || low === 't' || low === 'yes') {
      return { value: numericBool ? 1 : true };
    }
    if (low === 'false' || low === '0' || low === 'f' || low === 'no') {
      return { value: numericBool ? 0 : false };
    }
    return { value: rawInput, error: 'invalid_boolean' };
  }

  if (isIntegerType(base)) {
    if (!/^[+-]?\d+$/.test(trimmed)) {
      return { value: rawInput, error: 'invalid_number' };
    }
    const big = BigInt(trimmed);
    if (big >= BigInt(Number.MIN_SAFE_INTEGER) && big <= BigInt(Number.MAX_SAFE_INTEGER)) {
      return { value: Number(trimmed) };
    }
    // Preserve exact canonical digits for 64-bit integers beyond JS Number.MAX_SAFE_INTEGER.
    return { value: big.toString() };
  }

  if (isFloatType(base)) {
    if (trimmed === '' || !/^[+-]?(\d+(\.\d*)?|\.\d+)([eE][+-]?\d+)?$/.test(trimmed)) {
      return { value: rawInput, error: 'invalid_number' };
    }
    const n = Number(trimmed);
    if (!Number.isFinite(n)) {
      return { value: rawInput, error: 'invalid_number' };
    }
    return { value: n };
  }

  return { value: rawInput };
}
