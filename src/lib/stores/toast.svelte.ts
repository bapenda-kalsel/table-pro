//! App-wide toast notifications — replaces native alert() popups.

export type ToastKind = 'error' | 'success' | 'info';

export interface ToastItem {
  id: number;
  kind: ToastKind;
  message: string;
}

class ToastStore {
  items = $state<ToastItem[]>([]);
  private seq = 0;
  private timers = new Map<number, ReturnType<typeof setTimeout>>();

  private push(kind: ToastKind, message: string, timeout: number) {
    const id = ++this.seq;
    this.items.push({ id, kind, message });
    const timer = setTimeout(() => this.dismiss(id), timeout);
    this.timers.set(id, timer);
  }

  error(message: string) {
    this.push('error', message, 7000);
  }

  success(message: string) {
    this.push('success', message, 4000);
  }

  info(message: string) {
    this.push('info', message, 4000);
  }

  dismiss(id: number) {
    const timer = this.timers.get(id);
    if (timer !== undefined) {
      clearTimeout(timer);
      this.timers.delete(id);
    }
    this.items = this.items.filter((t) => t.id !== id);
  }
}

export const toasts = new ToastStore();
