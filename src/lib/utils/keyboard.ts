/** Detect macOS so primary shortcuts use Cmd on macOS and Ctrl on Windows/Linux. */
export function isMacPlatform(): boolean {
  if (typeof navigator === 'undefined') return false;
  const plat = (navigator as Navigator & { userAgentData?: { platform?: string } }).userAgentData?.platform
    ?? navigator.platform
    ?? navigator.userAgent
    ?? '';
  return /mac|iphone|ipad|ipod/i.test(plat);
}

export interface KeyEventLike {
  key: string;
  metaKey: boolean;
  ctrlKey: boolean;
  shiftKey: boolean;
  altKey: boolean;
}

/**
 * True when the platform's primary shortcut modifier (Cmd on macOS, Ctrl on
 * Windows/Linux) is held, and neither Alt nor the opposite modifier is held.
 */
export function hasPrimaryModifier(e: KeyEventLike, mac = isMacPlatform()): boolean {
  if (e.altKey) return false;
  return mac ? e.metaKey && !e.ctrlKey : e.ctrlKey && !e.metaKey;
}

/**
 * Match a keyboard shortcut case-insensitively with exact shift/modifier checks.
 */
export function matchesShortcut(
  e: KeyEventLike,
  key: string,
  opts: { mod?: boolean; shift?: boolean; mac?: boolean } = {},
): boolean {
  const { mod = true, shift = false, mac = isMacPlatform() } = opts;
  if (e.key.toLowerCase() !== key.toLowerCase()) return false;
  if (e.shiftKey !== shift) return false;
  if (mod) return hasPrimaryModifier(e, mac);
  return !e.metaKey && !e.ctrlKey && !e.altKey;
}

/**
 * True when the event target is an editable control (input, textarea, select,
 * contentEditable, or inside a CodeMirror editor), where single-key shortcuts
 * like Space must not be hijacked.
 */
export function isEditableTarget(target: EventTarget | null): boolean {
  if (!target || typeof target !== 'object') return false;
  const el = target as {
    tagName?: string;
    isContentEditable?: boolean;
    closest?: (selector: string) => unknown;
  };
  const tag = el.tagName?.toUpperCase();
  if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT') return true;
  if (el.isContentEditable) return true;
  if (typeof el.closest === 'function' && el.closest('.cm-editor, [contenteditable="true"]')) {
    return true;
  }
  return false;
}

/**
 * Shortcut hints are written with macOS symbols; spell them out on other
 * platforms, where the same shortcuts are bound to Ctrl.
 */
export function shortcutLabel(text: string, mac = isMacPlatform()): string {
  if (mac) return text;
  return text
    .replaceAll('⌘', 'Ctrl+')
    .replaceAll('⇧', 'Shift+')
    .replaceAll('⏎', 'Enter')
    .replaceAll('⌫', 'Backspace');
}
