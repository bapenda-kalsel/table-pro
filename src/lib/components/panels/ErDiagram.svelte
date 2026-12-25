<script lang="ts">
  import { onDestroy, untrack } from 'svelte';
  import { workspace } from '$lib/stores/workspace.svelte';
  import { confirmDialog } from '$lib/stores/confirm.svelte';
  import { toasts } from '$lib/stores/toast.svelte';
  import { api } from '$lib/api';
  import { isApprovalCancelled, withProdGuard } from '$lib/api/approval';
  import { apiErrorMessage } from '$lib/api/errors';
  import type { FullTableSchema } from '$lib/types';
  import { Network, RefreshCw, ZoomIn, ZoomOut, Maximize, LayoutGrid, KeyRound, Link, Table, Eye, Link2, X, AlertTriangle, Check } from 'lucide-svelte';
  import { masonryLayout } from '$lib/utils/erdLayout';
  import { t } from '$lib/i18n/i18n.svelte';
  import { buildAddFkSql, FK_ACTIONS } from '$lib/utils/sql';

  const NODE_W = 260;
  const HEADER_H = 30;
  const ROW_H = 19;
  const PAD = 8;
  const MIN_ZOOM = 0.2;
  const MAX_ZOOM = 2;

  let schemas = $state<Record<string, FullTableSchema>>({});
  let loading = $state(true);
  let zoom = $state(1.0);
  let drag = $state<{ table: string; dx: number; dy: number } | null>(null);
  let hoveredEdge = $state<number | null>(null);

  // --- Visual relation builder (phpMyAdmin Designer style) ---
  let linkMode = $state(false);
  let linkSource = $state<{ table: string; column: string } | null>(null);
  let fkTarget = $state<{ table: string; column: string } | null>(null);
  let fkName = $state('');
  let fkOnDelete = $state('NO ACTION');
  let fkOnUpdate = $state('NO ACTION');
  let fkBusy = $state(false);
  let fkError = $state<string | null>(null);
  let fkToast = $state<string | null>(null);
  let fkToastTimer: ReturnType<typeof setTimeout> | null = null;
  let loadSeq = 0;

  onDestroy(() => {
    loadSeq++;
    if (fkToastTimer !== null) clearTimeout(fkToastTimer);
  });

  $effect(() => {
    if (fkTarget && linkSource) {
      workspace.openLocalModal('erd-fk-modal');
      return () => workspace.closeLocalModal('erd-fk-modal');
    }
  });

  function toggleLinkMode() {
    linkMode = !linkMode;
    linkSource = null;
  }

  function onColumnClick(table: string, column: string) {
    if (!linkMode) return;
    if (!linkSource) {
      linkSource = { table, column };
    } else {
      fkTarget = { table, column };
      fkName = `fk_${linkSource.table}_${linkSource.column}`;
      fkOnDelete = 'NO ACTION';
      fkOnUpdate = 'NO ACTION';
      fkError = null;
    }
  }

  function closeFkModal() {
    fkTarget = null;
    fkError = null;
  }

  function cancelLink() {
    linkMode = false;
    linkSource = null;
    fkTarget = null;
  }

  let fkPreviewSql = $derived(
    linkSource && fkTarget
      ? buildAddFkSql(
          fkName.trim() || `fk_${linkSource.table}_${linkSource.column}`,
          linkSource.table,
          linkSource.column,
          fkTarget.table,
          fkTarget.column,
          fkOnDelete,
          fkOnUpdate,
          workspace.activeConnection?.driver ?? 'sqlite',
        )
      : '',
  );

  async function createFk() {
    const src = linkSource;
    const tgt = fkTarget;
    const connId = workspace.activeConnection?.id;
    if (!src || !tgt || !connId || fkBusy) return;
    const epoch = workspace.sessionEpoch;
    let created = false;
    fkBusy = true;
    fkError = null;
    try {
      const msg = await withProdGuard((tok) =>
        api.addForeignKey({
          connectionId: connId,
          constraintName: fkName.trim() || `fk_${src.table}_${src.column}`,
          table: src.table,
          column: src.column,
          refTable: tgt.table,
          refColumn: tgt.column,
          onDelete: fkOnDelete,
          onUpdate: fkOnUpdate,
          confirmToken: tok,
        })
      );
      created = true;
      if (epoch !== workspace.sessionEpoch) return;
      fkToast = msg;
      if (fkToastTimer !== null) clearTimeout(fkToastTimer);
      fkToastTimer = setTimeout(() => {
        fkToast = null;
        fkToastTimer = null;
      }, 8000);
      cancelLink();
    } catch (err: unknown) {
      if (isApprovalCancelled(err)) return;
      if (epoch === workspace.sessionEpoch) {
        fkError = apiErrorMessage(err);
      }
    } finally {
      fkBusy = false;
    }

    if (created && epoch === workspace.sessionEpoch) {
      try {
        await load();
      } catch (err: unknown) {
        toasts.info(t('common.refresh_failed', { err: apiErrorMessage(err) }));
      }
      await workspace.refreshAfterMutation({ schema: true, logs: true });
    }
  }

  interface Edge {
    fromTable: string;
    fromCol: string;
    toTable: string;
    toCol: string;
  }

  let edges = $derived.by<Edge[]>(() => {
    const out: Edge[] = [];
    for (const [t, s] of Object.entries(schemas)) {
      for (const fk of s.foreign_keys) {
        if (schemas[fk.referenced_table]) {
          out.push({
            fromTable: t,
            fromCol: fk.from_column,
            toTable: fk.referenced_table,
            toCol: fk.to_column ?? '',
          });
        }
      }
    }
    return out;
  });

  function applyDefaultLayout(resetAll = false) {
    const auto = masonryLayout(
      Object.entries(schemas).map(([name, s]) => ({ name, height: nodeHeight(s) })),
      { width: NODE_W, gapX: 60, gapY: 40, originX: 40, originY: 40 },
    );
    workspace.erdPositions = resetAll ? auto : { ...auto, ...workspace.erdPositions };
  }

  async function load() {
    const connId = workspace.activeConnection?.id;
    if (!connId) return;
    const seq = ++loadSeq;
    const epoch = workspace.sessionEpoch;
    const tablesSnapshot = [...workspace.tables];
    loading = true;
    const map: Record<string, FullTableSchema> = {};
    for (const tbl of tablesSnapshot) {
      if (seq !== loadSeq || epoch !== workspace.sessionEpoch) return;
      try {
        map[tbl.name] = await api.getFullSchema(connId, tbl.name);
      } catch {
        // skip unreadable objects
      }
    }
    if (seq !== loadSeq || epoch !== workspace.sessionEpoch) return;
    schemas = map;
    applyDefaultLayout();
    loading = false;
  }

  $effect(() => {
    // reload when connection/table list changes
    const connId = workspace.activeConnection?.id;
    const _tables = workspace.tables;
    void _tables;
    if (connId) {
      untrack(() => load());
    }
  });

  function nodeHeight(s: FullTableSchema): number {
    return HEADER_H + s.columns.length * ROW_H + PAD;
  }

  function colRowY(table: string, colName: string): number {
    const s = schemas[table];
    const pos = workspace.erdPositions[table] ?? { x: 0, y: 0 };
    const idx = s ? s.columns.findIndex((c) => c.name === colName) : -1;
    const i = idx === -1 ? 0 : idx;
    return pos.y + HEADER_H + i * ROW_H + ROW_H / 2;
  }

  function edgePath(e: Edge): string {
    const fs = workspace.erdPositions[e.fromTable] ?? { x: 0, y: 0 };
    const ts = workspace.erdPositions[e.toTable] ?? { x: 0, y: 0 };
    const sy = colRowY(e.fromTable, e.fromCol);
    const ty = colRowY(e.toTable, e.toCol);
    // FK leaf (many side) -> PK parent (one side)
    const sx = fs.x + NODE_W;
    const tx = ts.x;
    const dx = Math.max(40, Math.abs(tx - sx) / 2);
    return `M ${sx} ${sy} C ${sx + dx} ${sy}, ${tx - dx} ${ty}, ${tx} ${ty}`;
  }

  function startDrag(e: PointerEvent, table: string) {
    const pos = workspace.erdPositions[table];
    if (!pos) return;
    drag = { table, dx: e.clientX / zoom - pos.x, dy: e.clientY / zoom - pos.y };
  }

  function onPointerMove(e: PointerEvent) {
    if (!drag) return;
    workspace.erdPositions[drag.table] = {
      x: Math.max(0, e.clientX / zoom - drag.dx),
      y: Math.max(0, e.clientY / zoom - drag.dy),
    };
  }

  function endDrag() {
    drag = null;
  }

  function autoLayout() {
    applyDefaultLayout(true);
  }

  function handleKeyDown(e: KeyboardEvent) {
    if (confirmDialog.current || e.defaultPrevented || e.key !== 'Escape') return;
    if (fkTarget && !fkBusy) {
      e.preventDefault();
      e.stopImmediatePropagation();
      closeFkModal();
    } else if (!workspace.hasOpenModal && linkMode) {
      e.preventDefault();
      e.stopImmediatePropagation();
      cancelLink();
    }
  }

  let viewport = $state<HTMLDivElement>();

  function fitToWindow() {
    if (!viewport) return;
    const scale = Math.min(viewport.clientWidth / canvasSize.w, viewport.clientHeight / canvasSize.h);
    zoom = Math.min(1, Math.max(MIN_ZOOM, Math.floor(scale * 100) / 100));
    viewport.scrollTo({ left: 0, top: 0 });
  }

  // canvas size = furthest node + margin
  let canvasSize = $derived.by(() => {
    let w = 400;
    let h = 300;
    for (const [name, pos] of Object.entries(workspace.erdPositions)) {
      const s = schemas[name];
      if (!s) continue;
      w = Math.max(w, pos.x + NODE_W + 40);
      h = Math.max(h, pos.y + nodeHeight(s) + 40);
    }
    return { w, h };
  });
</script>

{#snippet tableIcon(type?: string)}
  {#if type === 'view'}
    <Eye class="w-3.5 h-3.5 text-muted shrink-0" />
  {:else}
    <Table class="w-3.5 h-3.5 text-accent shrink-0" />
  {/if}
{/snippet}

<svelte:window onpointermove={onPointerMove} onpointerup={endDrag} onkeydown={handleKeyDown} />

<div class="flex-1 flex flex-col h-full bg-app text-xs select-none overflow-hidden">
  <!-- Toolbar -->
  <div class="h-10 border-b border-edge bg-panel flex items-center justify-between px-4">
    <div class="flex items-center gap-2 font-semibold text-fg">
      <Network class="w-4 h-4 text-accent" />
      <span>{t('erd.title')}</span>
      <span class="text-[11px] text-faint font-mono">
        {t('erd.summary', { tables: Object.keys(schemas).length, rels: edges.length })}
      </span>
    </div>
    <div class="flex items-center gap-1">
      <button
        class={`flex items-center gap-1.5 px-2.5 py-1 rounded-md text-[11px] font-semibold transition-colors ${
          linkMode
            ? 'bg-accent-soft border border-accent-edge text-accent'
            : 'hover:bg-hover text-muted border border-transparent'
        }`}
        onclick={toggleLinkMode}
        title={t('erd.new_relation')}
      >
        <Link2 class="w-3.5 h-3.5" />
        <span>{t('erd.new_relation')}</span>
      </button>
      <div class="w-px h-4 bg-strong mx-1"></div>
      <button class="p-1.5 rounded hover:bg-hover text-muted" onclick={() => (zoom = Math.max(MIN_ZOOM, zoom - 0.15))} title={t('erd.zoom_out')} aria-label={t('erd.zoom_out')}>
        <ZoomOut class="w-3.5 h-3.5" />
      </button>
      <span class="w-10 text-center text-[11px] font-mono text-muted">{Math.round(zoom * 100)}%</span>
      <button class="p-1.5 rounded hover:bg-hover text-muted" onclick={() => (zoom = Math.min(MAX_ZOOM, zoom + 0.15))} title={t('erd.zoom_in')} aria-label={t('erd.zoom_in')}>
        <ZoomIn class="w-3.5 h-3.5" />
      </button>
      <button class="p-1.5 rounded hover:bg-hover text-muted ml-1" onclick={fitToWindow} title={t('erd.fit')} aria-label={t('erd.fit')}>
        <Maximize class="w-3.5 h-3.5" />
      </button>
      <button class="p-1.5 rounded hover:bg-hover text-muted" onclick={autoLayout} title={t('erd.autolayout')} aria-label={t('erd.autolayout')}>
        <LayoutGrid class="w-3.5 h-3.5" />
      </button>
      <button class="p-1.5 rounded hover:bg-hover text-muted" onclick={load} title={t('erd.reload')} aria-label={t('erd.reload')}>
        <RefreshCw class="w-3.5 h-3.5" />
      </button>
    </div>
  </div>

  <!-- Link-mode banner -->
  {#if linkMode}
    <div class="h-9 shrink-0 border-b border-accent-edge bg-accent-soft flex items-center gap-2 px-3 text-[11px] text-accent">
      <Link2 class="w-3 h-3" />
      <span>{linkSource ? t('erd.link_pick_second') : t('erd.link_pick_first')}</span>
      {#if linkSource}
        <span class="font-mono font-semibold text-fg">{linkSource.table}.{linkSource.column}</span>
      {/if}
      <button class="ml-auto flex items-center gap-1 px-1.5 py-0.5 rounded hover:bg-hover text-fg2" onclick={cancelLink}>
        <X class="w-3 h-3" /> {t('common.cancel')}
      </button>
    </div>
  {/if}

  <!-- FK created toast -->
  {#if fkToast}
    <div class="border-b border-ok-edge bg-ok-bg px-3 py-1.5 text-[11px] text-ok flex items-center gap-2">
      <Check class="w-3 h-3" /> <span class="truncate font-mono">{fkToast}</span>
    </div>
  {/if}

  <!-- Canvas -->
  <div bind:this={viewport} class="flex-1 overflow-auto relative" style="background-image: radial-gradient(circle, var(--border-strong) 1px, transparent 1px); background-size: 24px 24px;">
    {#if loading}
      <!-- Layout-matched skeletal canvas nodes -->
      <div class="p-10 grid grid-cols-3 gap-12 max-w-4xl animate-pulse" role="status" aria-label={t('erd.loading')}>
        {#each Array(3) as _}
          <div class="rounded-lg border border-strong bg-panel shadow-xl overflow-hidden">
            <div class="h-[30px] px-2.5 flex items-center gap-2 bg-elevated border-b border-strong">
              <div class="w-3.5 h-3.5 rounded bg-subtle"></div>
              <div class="h-2.5 w-24 rounded bg-subtle"></div>
            </div>
            <div class="p-2.5 space-y-2">
              {#each Array(5) as _}
                <div class="flex justify-between gap-2">
                  <div class="h-2 w-20 rounded bg-elevated"></div>
                  <div class="h-2 w-10 rounded bg-subtle"></div>
                </div>
              {/each}
            </div>
          </div>
        {/each}
      </div>
    {:else if Object.keys(schemas).length === 0}
      <div class="p-12 flex flex-col items-center justify-center text-center gap-2.5 text-faint">
        <div class="w-10 h-10 rounded-xl bg-panel border border-edge flex items-center justify-center text-muted">
          <Network class="w-5 h-5" />
        </div>
        <div class="text-xs text-muted">{t('erd.empty')}</div>
      </div>
    {:else}
      <!-- Sized to the scaled canvas so the scroll area matches the zoom level. -->
      <div style={`width: ${canvasSize.w * zoom}px; height: ${canvasSize.h * zoom}px;`}>
      <div
        class="relative origin-top-left"
        style={`width: ${canvasSize.w}px; height: ${canvasSize.h}px; transform: scale(${zoom});`}
      >
        <!-- Edges (SVG layer beneath nodes) -->
        <svg class="absolute inset-0 pointer-events-none" width={canvasSize.w} height={canvasSize.h}>
          {#each edges as e, i}
            <!-- svelte-ignore a11y_no_static_element_interactions -->
            <path
              d={edgePath(e)}
              fill="none"
              stroke={hoveredEdge === i ? 'var(--accent)' : 'var(--border-strong)'}
              stroke-width={hoveredEdge === i ? 2 : 1.2}
              class="pointer-events-auto cursor-help transition-all"
              onmouseenter={() => (hoveredEdge = i)}
              onmouseleave={() => (hoveredEdge = null)}
            >
              <title>{e.fromTable}.{e.fromCol} → {e.toTable}.{e.toCol}</title>
            </path>
            <!-- crow's-foot-ish marker on the "one" side -->
            {@const pos = workspace.erdPositions[e.toTable] ?? { x: 0, y: 0 }}
            <circle cx={pos.x} cy={colRowY(e.toTable, e.toCol)} r="3" fill={hoveredEdge === i ? 'var(--accent)' : 'var(--text-faint)'} />
          {/each}
        </svg>

        <!-- Table nodes -->
        {#each Object.entries(schemas) as [name, s]}
          {@const pos = workspace.erdPositions[name] ?? { x: 40, y: 40 }}
          <div
            class={`absolute rounded-lg border bg-panel shadow-xl overflow-hidden ${
              drag?.table === name ? 'border-accent z-20' : 'border-strong z-10'
            }`}
            style={`left: ${pos.x}px; top: ${pos.y}px; width: ${NODE_W}px;`}
          >
            <!-- Node header (drag handle) -->
            <div
              class="h-[30px] px-2.5 flex items-center gap-2 bg-elevated border-b border-strong cursor-grab active:cursor-grabbing"
              onpointerdown={(e) => startDrag(e, name)}
              role="button"
              tabindex="0"
            >
              {@render tableIcon(workspace.tables.find((t) => t.name === name)?.table_type)}
              <span class="font-bold text-fg truncate text-xs" title={name}>{name}</span>
              <span class="ml-auto shrink-0 whitespace-nowrap text-[10px] text-faint font-mono">{t('erd.cols', { count: s.columns.length })}</span>
            </div>
            <!-- Columns -->
            <div class="font-mono text-[11px]">
              {#each s.columns as c}
                <div
                  class={`h-[19px] px-2.5 flex items-center gap-1.5 border-b border-edge/40 text-fg2 truncate ${
                    linkMode ? 'cursor-crosshair hover:bg-accent-soft' : ''
                  } ${linkSource?.table === name && linkSource?.column === c.name ? 'bg-accent-soft text-accent font-semibold' : ''}`}
                  role={linkMode ? 'button' : undefined}
                  onclick={() => onColumnClick(name, c.name)}
                >
                  {#if c.is_primary_key}
                    <KeyRound class="w-3 h-3 text-warn shrink-0" />
                  {:else if s.foreign_keys.some((f) => f.from_column === c.name)}
                    <Link class="w-3 h-3 text-accent shrink-0" />
                  {:else}
                    <span class="w-3 shrink-0"></span>
                  {/if}
                  <span class={`truncate ${c.is_primary_key ? 'text-warn font-semibold' : ''}`}>{c.name}</span>
                  <span class="ml-auto text-faint text-[10px] shrink-0 max-w-[45%] truncate" title={c.data_type}>{c.data_type || 'ANY'}</span>
                </div>
              {/each}
            </div>
          </div>
        {/each}
      </div>
      </div>
    {/if}
  </div>

  <!-- Legend -->
  <div class="h-7 shrink-0 border-t border-edge bg-subtle flex items-center gap-4 whitespace-nowrap overflow-hidden px-3 text-[11px] text-faint">
    <span class="flex items-center gap-1"><KeyRound class="w-3 h-3 text-warn" /> {t('erd.legend_pk')}</span>
    <span class="flex items-center gap-1"><Link class="w-3 h-3 text-accent" /> {t('erd.legend_fk')}</span>
    <span class="flex items-center gap-1"><span class="inline-block w-4 h-px bg-faint"></span> {t('erd.legend_rel')}</span>
    <span class="ml-auto">{t('erd.legend_hint')}</span>
  </div>

  <!-- FK creation modal -->
  {#if fkTarget && linkSource}
    <div class="fixed inset-0 bg-black/60 backdrop-blur-[2px] flex items-center justify-center z-50 p-4">
      <div
        class="bg-panel border border-strong rounded-xl w-full max-w-md shadow-2xl overflow-hidden"
        role="dialog"
        aria-modal="true"
        aria-label={t('fk.title')}
      >
        <div class="px-4 py-3 border-b border-edge bg-elevated flex items-center justify-between">
          <div class="flex items-center gap-2 text-fg font-semibold text-sm">
            <Link2 class="w-4 h-4 text-accent" />
            <span>{t('fk.title')}</span>
          </div>
          <button
            class="p-1.5 rounded hover:bg-hover text-faint disabled:opacity-40"
            onclick={closeFkModal}
            disabled={fkBusy}
            aria-label={t('common.close')}
          >
            <X class="w-4 h-4" />
          </button>
        </div>

        <div class="p-4 space-y-3 text-xs">
          <div class="flex items-center gap-2 font-mono text-xs bg-app border border-edge rounded px-3 py-2">
            <span class="text-accent font-semibold">{linkSource.table}.{linkSource.column}</span>
            <span class="text-faint">→</span>
            <span class="text-warn font-semibold">{fkTarget.table}.{fkTarget.column}</span>
          </div>

          <label class="space-y-1 block">
            <span class="text-[11px] text-muted uppercase font-semibold">{t('fk.name')}</span>
            <input
              type="text"
              bind:value={fkName}
              class="w-full bg-input border border-strong rounded-md px-2.5 py-1.5 text-fg focus:border-accent outline-none font-mono text-xs"
            />
          </label>

          <div class="grid grid-cols-2 gap-2">
            <label class="space-y-1 block">
              <span class="text-[11px] text-muted uppercase font-semibold">{t('fk.on_delete')}</span>
              <select
                bind:value={fkOnDelete}
                class="w-full bg-input border border-strong rounded-md px-2.5 py-1.5 text-fg focus:border-accent outline-none"
              >
                {#each FK_ACTIONS as a}
                  <option value={a}>{a}</option>
                {/each}
              </select>
            </label>
            <label class="space-y-1 block">
              <span class="text-[11px] text-muted uppercase font-semibold">{t('fk.on_update')}</span>
              <select
                bind:value={fkOnUpdate}
                class="w-full bg-input border border-strong rounded-md px-2.5 py-1.5 text-fg focus:border-accent outline-none"
              >
                {#each FK_ACTIONS as a}
                  <option value={a}>{a}</option>
                {/each}
              </select>
            </label>
          </div>

          <div class="space-y-1">
            <div class="text-[11px] text-muted uppercase font-semibold">{t('fk.preview')}</div>
            <pre class="p-2.5 font-mono text-[11px] text-fg2 bg-app border border-edge rounded overflow-x-auto select-text">{fkPreviewSql}</pre>
          </div>

          {#if workspace.activeConnection?.driver === 'sqlite'}
            <div class="flex items-start gap-2 text-[11px] text-warn bg-warn-bg border border-warn-edge rounded px-2.5 py-2">
              <AlertTriangle class="w-3.5 h-3.5 shrink-0 mt-0.5" />
              <span>{t('fk.sqlite_note')}</span>
            </div>
          {/if}

          {#if fkError}
            <div class="p-2.5 bg-err-bg border border-err-edge rounded text-err font-mono text-[11px] break-all">
              {fkError}
            </div>
          {/if}
        </div>

        <div class="px-4 py-3 border-t border-edge bg-subtle flex justify-end gap-2">
          <button class="px-3 py-1.5 rounded-md hover:bg-hover text-muted hover:text-fg" onclick={closeFkModal}>
            {t('common.cancel')}
          </button>
          <button
            class="px-4 py-1.5 rounded-md bg-accent-strong hover:opacity-95 text-white font-semibold disabled:opacity-50"
            onclick={createFk}
            disabled={fkBusy}
          >
            {fkBusy ? t('fk.creating') : t('fk.create')}
          </button>
        </div>
      </div>
    </div>
  {/if}
</div>
