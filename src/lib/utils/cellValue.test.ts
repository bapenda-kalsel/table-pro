import { describe, expect, it } from 'vitest';
import {
  canonicalJson,
  extractPrimaryKey,
  formatCellForDisplay,
  formatCellForInput,
  isSameCellValue,
  parseEditedCellValue,
} from './cellValue';

describe('canonicalJson', () => {
  it('produces identical strings regardless of key insertion order', () => {
    expect(canonicalJson({ b: 2, a: 1 })).toBe(canonicalJson({ a: 1, b: 2 }));
    expect(canonicalJson({ x: [{ z: 1, y: 2 }] })).toBe(canonicalJson({ x: [{ y: 2, z: 1 }] }));
  });
});

describe('extractPrimaryKey', () => {
  it('returns null for tables with no primary key', () => {
    expect(extractPrimaryKey([1, 'a'], ['id', 'name'], [])).toBeNull();
  });

  it('extracts single, composite, and big-integer string primary keys without collision', () => {
    expect(extractPrimaryKey([10, 20, 'hi'], ['org_id', 'user_id', 'name'], ['org_id', 'user_id'])).toEqual({
      org_id: 10,
      user_id: 20,
    });
    const pk1 = extractPrimaryKey(['9007199254740992', 'a'], ['id', 'name'], ['id']);
    const pk2 = extractPrimaryKey(['9007199254740993', 'b'], ['id', 'name'], ['id']);
    expect(pk1).toEqual({ id: '9007199254740992' });
    expect(pk2).toEqual({ id: '9007199254740993' });
    expect(canonicalJson(pk1)).not.toBe(canonicalJson(pk2));
  });

  it('returns null when any composite PK column is missing or NULL', () => {
    expect(extractPrimaryKey([10, null], ['org_id', 'user_id'], ['org_id', 'user_id'])).toBeNull();
    expect(extractPrimaryKey([10], ['org_id'], ['org_id', 'user_id'])).toBeNull();
  });
});

describe('cell display & equality helpers', () => {
  it('formats null, primitives, and JSON objects cleanly', () => {
    expect(formatCellForDisplay(null)).toBe('NULL');
    expect(formatCellForDisplay({ k: 1 })).toBe('{"k":1}');
    expect(formatCellForInput(null)).toBe('');
    expect(formatCellForInput({ k: 1 })).toBe('{"k":1}');
  });

  it('detects identical values including null vs empty string distinction', () => {
    expect(isSameCellValue(null, null)).toBe(true);
    expect(isSameCellValue(null, '')).toBe(false);
    expect(isSameCellValue(42, '42')).toBe(false);
    expect(isSameCellValue({ a: 1, b: 2 }, { b: 2, a: 1 })).toBe(true);
  });
});

describe('parseEditedCellValue', () => {
  it('distinguishes explicit NULL from empty string', () => {
    expect(parseEditedCellValue('', { data_type: 'TEXT' }, true)).toEqual({ value: null });
    expect(parseEditedCellValue('', { data_type: 'TEXT' }, false)).toEqual({ value: '' });
  });

  it('parses safe integers to JS numbers and preserves big integers as canonical strings (no-op safe)', () => {
    expect(parseEditedCellValue('42', { data_type: 'INTEGER' }, false)).toEqual({ value: 42 });
    expect(parseEditedCellValue('-7', { data_type: 'INT4' }, false)).toEqual({ value: -7 });
    const bigParsed = parseEditedCellValue('9007199254740993', { data_type: 'BIGINT' }, false);
    expect(bigParsed).toEqual({ value: '9007199254740993' });
    expect(isSameCellValue(bigParsed.value, '9007199254740993')).toBe(true);
    expect(parseEditedCellValue('+9007199254740993', { data_type: 'BIGINT' }, false)).toEqual({
      value: '9007199254740993',
    });
    expect(parseEditedCellValue('-9007199254740992', { data_type: 'BIGINT' }, false)).toEqual({
      value: '-9007199254740992',
    });
    expect(parseEditedCellValue('18446744073709551615', { data_type: 'BIGINT UNSIGNED' }, false)).toEqual({
      value: '18446744073709551615',
    });
    expect(parseEditedCellValue('abc', { data_type: 'INTEGER' }, false).error).toBe('invalid_number');
  });

  it('parses floats and preserves DECIMAL/NUMERIC precision as strings', () => {
    expect(parseEditedCellValue('3.14', { data_type: 'REAL' }, false)).toEqual({ value: 3.14 });
    expect(parseEditedCellValue('12345678901234567890.1234', { data_type: 'NUMERIC(24,4)' }, false)).toEqual({
      value: '12345678901234567890.1234',
    });
    expect(parseEditedCellValue('NaN', { data_type: 'DOUBLE PRECISION' }, false).error).toBe('invalid_number');
  });

  it('parses booleans strictly and preserves numeric 1/0 representation for SQLite booleans', () => {
    expect(parseEditedCellValue('true', { data_type: 'BOOLEAN' }, false)).toEqual({ value: true });
    expect(parseEditedCellValue('0', { data_type: 'BOOL' }, false)).toEqual({ value: false });
    expect(parseEditedCellValue('maybe', { data_type: 'BOOLEAN' }, false).error).toBe('invalid_boolean');

    // SQLite BOOLEAN stored as 1/0: no-op edit stays 1/0 instead of staging phantom true/false
    const noopTrue = parseEditedCellValue('1', { data_type: 'BOOLEAN' }, false, 1);
    expect(noopTrue).toEqual({ value: 1 });
    expect(isSameCellValue(noopTrue.value, 1)).toBe(true);

    const noopFalse = parseEditedCellValue('0', { data_type: 'BOOLEAN' }, false, 0);
    expect(noopFalse).toEqual({ value: 0 });
    expect(isSameCellValue(noopFalse.value, 0)).toBe(true);

    expect(parseEditedCellValue('false', { data_type: 'BOOLEAN' }, false, 1)).toEqual({ value: 0 });
    expect(parseEditedCellValue('true', { data_type: 'BOOLEAN' }, false, 0)).toEqual({ value: 1 });
  });

  it('keeps leading-zero strings intact in TEXT/VARCHAR columns', () => {
    expect(parseEditedCellValue('00123', { data_type: 'VARCHAR(10)' }, false)).toEqual({
      value: '00123',
    });
  });
});
