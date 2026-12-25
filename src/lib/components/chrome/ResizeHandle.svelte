<script lang="ts">
  import { clampSize, savePaneSize, type PaneSizeConfig } from '$lib/utils/paneSize';

  let {
    size = $bindable(),
    config,
    axis,
    invert = false,
    label,
  }: {
    size: number;
    config: PaneSizeConfig;
    /** 'x' resizes width (vertical bar), 'y' resizes height (horizontal bar). */
    axis: 'x' | 'y';
    /** The pane sits after the handle, so dragging back makes it larger. */
    invert?: boolean;
    label: string;
  } = $props();

  let drag = $state<{ from: number; size: number } | null>(null);
  const sign = $derived(invert ? -1 : 1);

  function setSize(next: number) {
    size = clampSize(next, config.min, config.max);
  }

  /** The pane may be drawn smaller than the saved size in a small window. */
  function drawnSize(handle: HTMLElement): number {
    const pane = invert ? handle.nextElementSibling : handle.previousElementSibling;
    const rect = pane?.getBoundingClientRect();
    return rect ? (axis === 'x' ? rect.width : rect.height) : size;
  }

  function onPointerDown(e: PointerEvent) {
    if (e.button !== 0) return;
    e.preventDefault();
    const handle = e.currentTarget as HTMLElement;
    handle.setPointerCapture(e.pointerId);
    drag = { from: axis === 'x' ? e.clientX : e.clientY, size: drawnSize(handle) };
  }

  function onPointerMove(e: PointerEvent) {
    if (!drag) return;
    setSize(drag.size + sign * ((axis === 'x' ? e.clientX : e.clientY) - drag.from));
  }

  function endDrag() {
    if (!drag) return;
    drag = null;
    savePaneSize(config.key, size);
  }

  function onKeyDown(e: KeyboardEvent) {
    const [less, more] = axis === 'x' ? ['ArrowLeft', 'ArrowRight'] : ['ArrowUp', 'ArrowDown'];
    if (e.key !== less && e.key !== more) return;
    e.preventDefault();
    setSize(drawnSize(e.currentTarget as HTMLElement) + sign * (e.key === more ? 16 : -16));
    savePaneSize(config.key, size);
  }

  function reset() {
    setSize(config.initial);
    savePaneSize(config.key, size);
  }
</script>

<!-- A focusable separator is the ARIA pattern for a window splitter. -->
<!-- svelte-ignore a11y_no_noninteractive_tabindex, a11y_no_noninteractive_element_interactions -->
<div
  class={`relative shrink-0 z-20 touch-none transition-colors hover:bg-accent focus-visible:bg-accent focus:outline-none ${
    drag ? 'bg-accent' : 'bg-edge'
  } ${
    axis === 'x'
      ? 'w-px cursor-col-resize before:absolute before:inset-y-0 before:-left-1 before:-right-1'
      : 'h-px cursor-row-resize before:absolute before:inset-x-0 before:-top-1 before:-bottom-1'
  }`}
  role="separator"
  tabindex="0"
  title={label}
  aria-label={label}
  aria-orientation={axis === 'x' ? 'vertical' : 'horizontal'}
  aria-valuenow={size}
  aria-valuemin={config.min}
  aria-valuemax={config.max}
  onpointerdown={onPointerDown}
  onpointermove={onPointerMove}
  onpointerup={endDrag}
  onpointercancel={endDrag}
  onkeydown={onKeyDown}
  ondblclick={reset}
></div>
