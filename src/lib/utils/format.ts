/** "1.8M" style count for narrow places; exact below 1,000. */
export function compactCount(n: number, locale: string): string {
  return new Intl.NumberFormat(locale, { notation: 'compact', maximumFractionDigits: 1 }).format(n);
}

/** Column types whose values read best right-aligned. */
export function isNumericType(type?: string | null): boolean {
  if (!type || type.includes('[')) return false;
  const ty = type.trim().toLowerCase();
  if (ty === 'tinyint(1)') return false;
  return /^((tiny|small|medium|big)?int(eger)?\d?|(small|big)?serial\d?|decimal|dec|numeric|number|real|float\d?|double|money)\b/.test(ty);
}
