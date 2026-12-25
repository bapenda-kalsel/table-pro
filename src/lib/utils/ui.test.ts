import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { shortcutLabel } from './keyboard';
import { masonryLayout } from './erdLayout';
import { clampSize, loadPaneSize, savePaneSize } from './paneSize';
import { compactCount, isNumericType } from './format';

describe('shortcutLabel', () => {
  it('keeps the symbols on macOS', () => {
    expect(shortcutLabel('Find (⌘⇧F)', true)).toBe('Find (⌘⇧F)');
  });

  it('spells the keys out on Windows and Linux', () => {
    expect(shortcutLabel('Find (⌘⇧F)', false)).toBe('Find (Ctrl+Shift+F)');
    expect(shortcutLabel('⌘⏎', false)).toBe('Ctrl+Enter');
    expect(shortcutLabel('⌘⌫', false)).toBe('Ctrl+Backspace');
  });
});

describe('masonryLayout', () => {
  const opts = { width: 200, gapX: 50, gapY: 30, originX: 10, originY: 20 };

  it('never overlaps cards, however tall they are', () => {
    const items = [300, 40, 900, 120, 60, 500, 80].map((height, i) => ({ name: `t${i}`, height }));
    const pos = masonryLayout(items, opts);
    for (const a of items) {
      for (const b of items) {
        if (a.name === b.name) continue;
        const [p, q] = [pos[a.name], pos[b.name]];
        const apart =
          p.x + opts.width <= q.x || q.x + opts.width <= p.x || p.y + a.height <= q.y || q.y + b.height <= p.y;
        expect(apart, `${a.name} overlaps ${b.name}`).toBe(true);
      }
    }
  });

  it('returns nothing for an empty schema', () => {
    expect(masonryLayout([], opts)).toEqual({});
  });
});

describe('pane sizes', () => {
  beforeEach(() => {
    const store = new Map<string, string>();
    vi.stubGlobal('localStorage', {
      getItem: (k: string) => store.get(k) ?? null,
      setItem: (k: string, v: string) => void store.set(k, v),
    });
  });
  afterEach(() => vi.unstubAllGlobals());

  it('clamps to the allowed range', () => {
    expect(clampSize(10, 100, 400)).toBe(100);
    expect(clampSize(999, 100, 400)).toBe(400);
    expect(clampSize(250.4, 100, 400)).toBe(250);
  });

  it('remembers a size and ignores broken or out-of-range values', () => {
    const cfg = { key: 'sidebar', initial: 240, min: 200, max: 420 };
    expect(loadPaneSize(cfg)).toBe(240);
    savePaneSize('sidebar', 300);
    expect(loadPaneSize(cfg)).toBe(300);
    savePaneSize('sidebar', 5000);
    expect(loadPaneSize(cfg)).toBe(420);
    localStorage.setItem('tablepro.pane.sidebar', 'oops');
    expect(loadPaneSize(cfg)).toBe(240);
  });
});

describe('format helpers', () => {
  it('shortens large row counts and keeps small ones exact', () => {
    expect(compactCount(993, 'en')).toBe('993');
    expect(compactCount(1840221, 'en')).toBe('1.8M');
  });

  it('recognises numeric column types without matching look-alikes', () => {
    for (const ty of ['INTEGER', 'bigint(20) unsigned', 'DECIMAL(18,2)', 'int4', 'double precision', 'REAL', 'numeric']) {
      expect(isNumericType(ty), ty).toBe(true);
    }
    for (const ty of ['TEXT', 'interval', 'point', 'TIMESTAMP', 'BOOLEAN', 'tinyint(1)', '', undefined, 'INT4[]']) {
      expect(isNumericType(ty), String(ty)).toBe(false);
    }
  });
});
