export interface PaneSizeConfig {
  key: string;
  initial: number;
  min: number;
  max: number;
}

const PREFIX = 'tablepro.pane.';

export function clampSize(value: number, min: number, max: number): number {
  return Math.round(Math.min(Math.max(value, min), max));
}

export function loadPaneSize({ key, initial, min, max }: PaneSizeConfig): number {
  try {
    const saved = Number.parseFloat(localStorage.getItem(PREFIX + key) ?? '');
    return Number.isFinite(saved) ? clampSize(saved, min, max) : initial;
  } catch {
    return initial;
  }
}

export function savePaneSize(key: string, value: number) {
  try {
    localStorage.setItem(PREFIX + key, String(value));
  } catch {
    // best-effort persistence
  }
}
