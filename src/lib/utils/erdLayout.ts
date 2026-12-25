export interface LayoutItem {
  name: string;
  height: number;
}

export interface LayoutOptions {
  width: number;
  gapX: number;
  gapY: number;
  originX: number;
  originY: number;
}

/** Place cards of varying height in the shortest column so none overlap. */
export function masonryLayout(
  items: LayoutItem[],
  { width, gapX, gapY, originX, originY }: LayoutOptions,
): Record<string, { x: number; y: number }> {
  const out: Record<string, { x: number; y: number }> = {};
  if (items.length === 0) return out;
  const columns: number[] = Array(Math.ceil(Math.sqrt(items.length))).fill(originY);
  for (const { name, height } of items) {
    const col = columns.indexOf(Math.min(...columns));
    out[name] = { x: originX + col * (width + gapX), y: columns[col] };
    columns[col] += height + gapY;
  }
  return out;
}
