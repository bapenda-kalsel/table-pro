import { describe, expect, it } from 'vitest';
import { hasPrimaryModifier, isEditableTarget, matchesShortcut } from './keyboard';

function keyEvent(overrides: Partial<{ key: string; metaKey: boolean; ctrlKey: boolean; shiftKey: boolean; altKey: boolean }>) {
  return {
    key: '',
    metaKey: false,
    ctrlKey: false,
    shiftKey: false,
    altKey: false,
    ...overrides,
  };
}

describe('hasPrimaryModifier & matchesShortcut', () => {
  it('uses Cmd on macOS and rejects Ctrl on macOS', () => {
    expect(hasPrimaryModifier(keyEvent({ metaKey: true }), true)).toBe(true);
    expect(hasPrimaryModifier(keyEvent({ ctrlKey: true }), true)).toBe(false);
    expect(matchesShortcut(keyEvent({ key: 't', metaKey: true }), 't', { mac: true })).toBe(true);
    expect(matchesShortcut(keyEvent({ key: 't', ctrlKey: true }), 't', { mac: true })).toBe(false);
  });

  it('uses Ctrl on Windows/Linux and rejects Meta', () => {
    expect(hasPrimaryModifier(keyEvent({ ctrlKey: true }), false)).toBe(true);
    expect(hasPrimaryModifier(keyEvent({ metaKey: true }), false)).toBe(false);
    expect(matchesShortcut(keyEvent({ key: 'w', ctrlKey: true }), 'w', { mac: false })).toBe(true);
  });

  it('matches letters case-insensitively (CapsLock safe) and enforces exact shift state', () => {
    expect(matchesShortcut(keyEvent({ key: 'T', metaKey: true }), 't', { mac: true })).toBe(true);
    expect(matchesShortcut(keyEvent({ key: 'f', metaKey: true, shiftKey: true }), 'f', { shift: true, mac: true })).toBe(true);
    expect(matchesShortcut(keyEvent({ key: 'F', metaKey: true, shiftKey: true }), 'f', { shift: false, mac: true })).toBe(false);
    expect(matchesShortcut(keyEvent({ key: 't', metaKey: true, altKey: true }), 't', { mac: true })).toBe(false);
  });
});

describe('isEditableTarget', () => {
  it('detects inputs, textareas, selects, contentEditable, and CodeMirror editors', () => {
    expect(isEditableTarget({ tagName: 'INPUT' } as unknown as EventTarget)).toBe(true);
    expect(isEditableTarget({ tagName: 'textarea' } as unknown as EventTarget)).toBe(true);
    expect(isEditableTarget({ tagName: 'SELECT' } as unknown as EventTarget)).toBe(true);
    expect(isEditableTarget({ tagName: 'DIV', isContentEditable: true } as unknown as EventTarget)).toBe(true);
    expect(
      isEditableTarget({
        tagName: 'DIV',
        closest: (sel: string) => (sel.includes('.cm-editor') ? {} : null),
      } as unknown as EventTarget),
    ).toBe(true);
    expect(
      isEditableTarget({
        tagName: 'TD',
        isContentEditable: false,
        closest: () => null,
      } as unknown as EventTarget),
    ).toBe(false);
    expect(isEditableTarget(null)).toBe(false);
  });
});
