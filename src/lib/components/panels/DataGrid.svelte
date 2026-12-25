<script lang="ts">
  import { onDestroy, tick, untrack } from 'svelte';
  import { SvelteSet } from 'svelte/reactivity';
  import { workspace } from '$lib/stores/workspace.svelte';
  import { confirmDialog } from '$lib/stores/confirm.svelte';
  import { api } from '$lib/api';
  import { apiErrorMessage } from '$lib/api/errors';
  import type { QueryResultData, TableColumnMetadata } from '$lib/types';
  import {
    Plus,
    Trash2,
    Save,
    RotateCcw,
    Code,
    Filter,
    ChevronLeft,
    ChevronRight,
    ChevronsLeft,
    ChevronsRight,
    Copy,
    X,
    Edit3,
    Download,
    FolderOpen,
    KeyRound,
    PanelRight,
    Table,
  } from 'lucide-svelte';
  import { openPath } from '@tauri-apps/plugin-opener';
  import { buildInsertSql } from '$lib/utils/sql';
  import {
    canonicalJson,
    extractPrimaryKey,
    formatCellForDisplay,
    formatCellForInput,
    isSameCellValue,
    parseEditedCellValue,
  } from '$lib/utils/cellValue';
  import { isEditableTarget, matchesShortcut } from '$lib/utils/keyboard';
  import { isNumericType } from '$lib/utils/format';
  import { focusOnMount } from '$lib/utils/actions';
  import { t } from '$lib/i18n/i18n.svelte';
  import { toasts } from '$lib/stores/toast.svelte';

  let { tableName }: { tableName: string } = $props();

  let loading = $state(false);
  let tableData = $state<QueryResultData | null>(null);
  let schema = $state<TableColumnMetadata[]>([]);
  let primaryKeys = $derived(schema.filter((c) => c.is_primary_key).map((c) => c.name));
  let schemaByName = $derived(new Map(schema.map((c) => [c.name, c])));

  // Pagination & Filtering
  let limit = $state(100);
  let offset = $state(0);
  let filterText = $state('');
  let sortBy = $state<string | null>(null);
  let sortDir = $state<'ASC' | 'DESC'>('ASC');

  let gridArea = $state<HTMLDivElement>();

  // Editing state
  let editingCell = $state<{
    rowIndex: number;
    colName: string;
    initialValue: unknown;
    dbValue: unknown;
  } | null>(null);
  let editValue = $state('');
  let editIsNull = $state(false);
  const selectedRows = new SvelteSet<number>();

  // Row Detail Drawer (Spacebar)
  let detailDrawerRow = $state<any[] | null>(null);
  let copiedKind = $state<string | null>(null);
  let copiedTimer: ReturnType<typeof setTimeout> | null = null;

  let loadSeq = 0;

  onDestroy(() => {
    loadSeq++;
    if (copiedTimer !== null) clearTimeout(copiedTimer);
  });

  function copyRowAs(kind: 'insert' | 'json') {
    if (!detailDrawerRow || !tableData) return;
    const obj: Record<string, unknown> = {};
    const columnTypes: Record<string, string> = {};
    tableData.columns.forEach((c, i) => {
      obj[c] = detailDrawerRow![i];
      const metaType = schemaByName.get(c)?.data_type ?? tableData!.column_types[i];
      if (metaType) columnTypes[c] = metaType;
    });
    const dialect = workspace.activeConnection?.driver ?? 'sqlite';
    const text =
      kind === 'insert'
        ? buildInsertSql(tableName, obj, dialect, columnTypes)
        : JSON.stringify(obj, null, 2);
    navigator.clipboard.writeText(text).catch(() => {});
    copiedKind = kind;
    if (copiedTimer !== null) clearTimeout(copiedTimer);
    copiedTimer = setTimeout(() => {
      copiedKind = null;
      copiedTimer = null;
    }, 1500);
  }

  // Bulk Edit Modal 
  let isBulkEditOpen = $state(false);
  let bulkEditColumn = $state('');
  let bulkEditValue = $state('');
  let bulkEditIsNull = $state(false);

  $effect(() => {
    if (isBulkEditOpen) {
      workspace.openLocalModal('datagrid-bulk-edit');
      return () => workspace.closeLocalModal('datagrid-bulk-edit');
    }
  });

  // Export menu
  let isExportMenuOpen = $state(false);

  async function exportTable(format: 'csv' | 'json' | 'sql' | 'xlsx') {
    const connId = workspace.activeConnection?.id;
    if (!connId) return;
    isExportMenuOpen = false;
    try {
      // Export respects the currently active WHERE filter.
      const res = await api.exportTable(connId, tableName, format, filterText || undefined);
      toasts.success(t('grid.exported_msg', { count: res.row_count, path: res.file_path }));
    } catch (err: unknown) {
      toasts.error(t('grid.export_failed') + apiErrorMessage(err));
    }
  }

  async function openExportsFolder() {
    isExportMenuOpen = false;
    try {
      await openPath(await api.getDataDir('exports'));
    } catch (err: unknown) {
      toasts.error(t('grid.open_exports_failed') + apiErrorMessage(err));
    }
  }

  // Staged changes for this table
  let staged = $derived(workspace.getStagedForTable(tableName));
  let totalStaged = $derived(workspace.getTotalStagedCount(tableName));

  let totalPages = $derived(Math.max(1, Math.ceil((tableData?.total_rows ?? 0) / limit)));
  let currentPage = $derived(Math.min(totalPages, Math.floor(offset / limit) + 1));

  function clearPageSelection() {
    selectedRows.clear();
    editingCell = null;
    detailDrawerRow = null;
  }

  function goToPage(page: number) {
    offset = Math.min(Math.max(page - 1, 0), totalPages - 1) * limit;
    clearPageSelection();
    loadData();
  }

  function applyFilter() {
    offset = 0;
    clearPageSelection();
    loadData();
  }

  function setLimit(n: number) {
    limit = n;
    offset = 0;
    clearPageSelection();
    loadData();
  }

  async function loadData() {
    const connId = workspace.activeConnection?.id;
    const targetTable = tableName;
    if (!connId || !targetTable) return;

    const seq = ++loadSeq;
    const epoch = workspace.sessionEpoch;
    const reqLimit = limit;
    const reqOffset = offset;
    const reqFilter = filterText || undefined;
    const reqSortBy = sortBy || undefined;
    const reqSortDir = sortDir;

    loading = true;
    try {
      const nextSchema = await api.getTableSchema(connId, targetTable);
      if (seq !== loadSeq || epoch !== workspace.sessionEpoch) return;

      const nextData = await api.getTableData(
        connId,
        targetTable,
        reqLimit,
        reqOffset,
        reqFilter,
        reqSortBy,
        reqSortDir,
      );
      if (seq !== loadSeq || epoch !== workspace.sessionEpoch) return;

      schema = nextSchema;
      tableData = nextData;
      clearPageSelection();

      // If rows were deleted and the current page is now past the end, jump to the last valid page.
      if (reqOffset > 0 && nextData.rows.length === 0 && nextData.total_rows > 0) {
        const lastPageOffset = Math.max(0, Math.floor((nextData.total_rows - 1) / reqLimit) * reqLimit);
        if (lastPageOffset !== offset) {
          offset = lastPageOffset;
          loadData();
        }
      }
    } catch (err: unknown) {
      if (seq === loadSeq && epoch === workspace.sessionEpoch) {
        toasts.error(t('grid.load_failed') + apiErrorMessage(err));
      }
    } finally {
      if (seq === loadSeq) {
        loading = false;
      }
    }
  }

  $effect(() => {
    // Track table, active connection, and commit/restore refresh signals explicitly.
    const tbl = tableName;
    const connId = workspace.activeConnection?.id;
    const _v = workspace.tableDataVersions[tbl] ?? 0;
    const _g = workspace.globalDataVersion;
    void _v;
    void _g;
    if (tbl && connId) {
      untrack(() => loadData());
    }
  });

  // Row identity: ONLY real primary-key columns. A table without a PK can
  // be browsed and inserted into, but never updated/deleted by position —
  // the backend enforces the same rule against metadata.
  let hasPk = $derived(primaryKeys.length > 0);

  function getPkValues(row: any[]): Record<string, any> | null {
    if (!tableData) return null;
    return extractPrimaryKey(row, tableData.columns, primaryKeys);
  }

  function startEdit(rowIndex: number, colName: string, currentValue: unknown, dbValue: unknown) {
    if (!hasPk) {
      toasts.info(t('grid.no_pk'));
      return;
    }
    editingCell = { rowIndex, colName, initialValue: currentValue, dbValue };
    editIsNull = currentValue === null || currentValue === undefined;
    editValue = formatCellForInput(currentValue);
  }

  function saveCellEdit(row: any[]): boolean {
    if (!editingCell || !tableData) return true;
    const { colName, initialValue, dbValue } = editingCell;
    const pkValues = getPkValues(row);
    if (!pkValues) {
      editingCell = null;
      return true;
    }

    const colMeta = schemaByName.get(colName);
    const origForType = typeof dbValue === 'number' ? dbValue : initialValue;
    const parsed = parseEditedCellValue(editValue, colMeta, editIsNull, origForType);
    if (parsed.error) {
      toasts.error(
        parsed.error === 'invalid_boolean'
          ? t('grid.invalid_boolean', { col: colName })
          : t('grid.invalid_number', { col: colName }),
      );
      editingCell = null;
      return false;
    }

    editingCell = null;

    // Skip staging if the value did not actually change (e.g. clicking out of a NULL or 1/0 boolean cell).
    if (isSameCellValue(parsed.value, initialValue)) {
      return true;
    }

    workspace.stageUpdate(tableName, pkValues, { [colName]: parsed.value }, { [colName]: dbValue });
    return true;
  }

  function addNewRow() {
    if (!tableData) return;
    const newRowObj: Record<string, any> = {};
    for (const col of tableData.columns) {
      newRowObj[col] = '';
    }
    workspace.stageInsert(tableName, newRowObj);
    // New rows are listed first: bring the latest one into view, ready to type.
    tick().then(() => {
      gridArea?.scrollTo({ top: 0, left: 0 });
      gridArea?.querySelectorAll<HTMLElement>('tr[data-staged-insert]').item(staged.inserts.length - 1)?.querySelector('input')?.focus();
    });
  }

  function toggleRowDetail() {
    const [rowIdx] = selectedRows;
    detailDrawerRow = detailDrawerRow ? null : (tableData?.rows[rowIdx] ?? null);
  }

  function clearFilter() {
    filterText = '';
    applyFilter();
  }

  function commitStagedInsertCell(rowObj: Record<string, any>, col: string): boolean {
    const raw = rowObj[col];
    if (raw === '' || raw === null || raw === undefined) return true;
    const colMeta = schemaByName.get(col);
    const parsed = parseEditedCellValue(String(raw), colMeta, false);
    if (parsed.error) {
      toasts.error(
        parsed.error === 'invalid_boolean'
          ? t('grid.invalid_boolean', { col })
          : t('grid.invalid_number', { col }),
      );
      return false;
    }
    rowObj[col] = parsed.value;
    return true;
  }

  /**
   * Flush and type-parse any active cell edit and all unblurred staged insert
   * cells before previewing or committing so raw text is never submitted.
   */
  function flushPendingEditsForSubmit(): boolean {
    if (editingCell && tableData) {
      const row = tableData.rows[editingCell.rowIndex];
      if (row && !saveCellEdit(row)) return false;
    }
    if (tableData) {
      for (const newRow of staged.inserts) {
        for (const col of tableData.columns) {
          if (!commitStagedInsertCell(newRow, col)) return false;
        }
      }
    }
    if (document.activeElement instanceof HTMLElement) {
      document.activeElement.blur();
    }
    return true;
  }

  function requestPreviewStaged() {
    if (totalStaged === 0) return;
    if (!flushPendingEditsForSubmit()) return;
    workspace.previewStaged(tableName, primaryKeys);
  }

  function requestCommitStaged() {
    if (totalStaged === 0) return;
    if (!flushPendingEditsForSubmit()) return;
    workspace.commitStaged(tableName, primaryKeys);
  }

  async function markDeleteSelected() {
    if (!tableData || selectedRows.size === 0 || !hasPk) return;
    const ok = await confirmDialog.ask({
      title: t('confirm.delete_rows_title'),
      message: t('confirm.delete_rows_msg', { count: selectedRows.size }),
      confirmLabel: t('confirm.delete'),
      danger: true,
    });
    if (!ok) return;
    for (const rowIdx of selectedRows) {
      const row = tableData.rows[rowIdx];
      const pkValues = row ? getPkValues(row) : null;
      if (pkValues) {
        workspace.stageDelete(tableName, pkValues);
      }
    }
    selectedRows.clear();
  }

  async function requestDiscard() {
    const ok = await confirmDialog.ask({
      title: t('confirm.discard_changes_title'),
      message: t('confirm.discard_changes_msg', { count: totalStaged, table: tableName }),
      confirmLabel: t('confirm.discard'),
      danger: true,
    });
    if (ok) workspace.discardChanges(tableName);
  }

  function applyBulkEdit() {
    if (!tableData || !bulkEditColumn || !hasPk) return;
    const colMeta = schemaByName.get(bulkEditColumn);
    const colIdx = tableData.columns.indexOf(bulkEditColumn);

    // Validate once before mutating staged changes.
    const probe = parseEditedCellValue(bulkEditValue, colMeta, bulkEditIsNull);
    if (probe.error) {
      toasts.error(
        probe.error === 'invalid_boolean'
          ? t('grid.invalid_boolean', { col: bulkEditColumn })
          : t('grid.invalid_number', { col: bulkEditColumn }),
      );
      return;
    }

    for (const rowIdx of selectedRows) {
      const row = tableData.rows[rowIdx];
      const pkValues = row ? getPkValues(row) : null;
      if (pkValues) {
        const dbVal = colIdx !== -1 ? row[colIdx] : undefined;
        const parsed = parseEditedCellValue(bulkEditValue, colMeta, bulkEditIsNull, dbVal);
        workspace.stageUpdate(
          tableName,
          pkValues,
          { [bulkEditColumn]: parsed.value },
          colIdx !== -1 ? { [bulkEditColumn]: dbVal } : undefined,
        );
      }
    }
    isBulkEditOpen = false;
    bulkEditIsNull = false;
    selectedRows.clear();
  }

  function toggleSort(colName: string) {
    if (sortBy === colName) {
      if (sortDir === 'ASC') {
        sortDir = 'DESC';
      } else {
        sortBy = null;
        sortDir = 'ASC';
      }
    } else {
      sortBy = colName;
      sortDir = 'ASC';
    }
    offset = 0;
    clearPageSelection();
    loadData();
  }

  // Keyboard navigation & spacebar for detail drawer
  function handleKeyDown(e: KeyboardEvent) {
    if (confirmDialog.current || e.defaultPrevented) return;

    if (e.key === 'Escape') {
      if (isBulkEditOpen) {
        e.preventDefault();
        e.stopImmediatePropagation();
        isBulkEditOpen = false;
      } else if (!workspace.hasOpenModal && isExportMenuOpen) {
        e.preventDefault();
        e.stopImmediatePropagation();
        isExportMenuOpen = false;
      } else if (!workspace.hasOpenModal && detailDrawerRow) {
        e.preventDefault();
        e.stopImmediatePropagation();
        detailDrawerRow = null;
      }
      return;
    }

    if (workspace.hasOpenModal || isBulkEditOpen) return;

    if (e.key === ' ' && selectedRows.size === 1 && !editingCell && !isEditableTarget(e.target)) {
      e.preventDefault();
      toggleRowDetail();
    } else if (matchesShortcut(e, 's', { mod: true })) {
      e.preventDefault();
      requestPreviewStaged();
    } else if (matchesShortcut(e, 'i', { mod: true })) {
      e.preventDefault();
      addNewRow();
    } else if (matchesShortcut(e, 'Backspace', { mod: true }) && !isEditableTarget(e.target)) {
      e.preventDefault();
      markDeleteSelected();
    }
  }
</script>

<svelte:window onkeydown={handleKeyDown} onclick={() => (isExportMenuOpen = false)} />

<div class="flex-1 flex flex-col h-full bg-app text-xs select-none overflow-hidden relative">
  <!-- Toolbar: Filter bar & Actions -->
  <div class="h-10 shrink-0 border-b border-edge bg-panel flex items-center justify-between px-3 gap-2">
    <!-- Filter Builder -->
    <div class="flex items-center gap-2 flex-1 min-w-0 max-w-lg">
      <Filter class="w-3.5 h-3.5 shrink-0 text-muted" />
      <input
        type="text"
        aria-label={t('grid.filter_placeholder')}
        placeholder={t('grid.filter_placeholder')}
        bind:value={filterText}
        onkeydown={(e) => e.key === 'Enter' && applyFilter()}
        class="w-full bg-input border border-edge rounded-md px-2.5 py-1 text-fg placeholder-faint focus:outline-none focus:border-accent transition-colors font-mono text-xs"
      />
      <button
        class="px-2.5 py-1 rounded-md bg-elevated hover:bg-hover border border-edge text-fg2 font-medium transition-colors"
        onclick={applyFilter}
      >
        {t('common.apply')}
      </button>
    </div>

    <!-- Actions: Add Row, Delete Row, Bulk Edit, Discard, Commit -->
    <div class="flex items-center gap-1.5 shrink-0">
      <button
        class="flex items-center gap-1 px-2.5 py-1 rounded-md bg-elevated hover:bg-hover border border-edge text-fg transition-colors"
        onclick={addNewRow}
        title={t('grid.add_row_hint')}
      >
        <Plus class="w-3.5 h-3.5 text-accent" />
        <span>{t('grid.add_row')}</span>
      </button>

      <!-- Export dropdown -->
      <div class="relative">
        <button
          class="flex items-center gap-1 px-2.5 py-1 rounded-md bg-elevated hover:bg-hover border border-edge text-fg transition-colors"
          onclick={(e) => {
            e.stopPropagation();
            isExportMenuOpen = !isExportMenuOpen;
          }}
          title={t('grid.export_hint')}
        >
          <Download class="w-3.5 h-3.5 text-muted" />
          <span>{t('common.export')}</span>
        </button>
        {#if isExportMenuOpen}
          <div
            class="absolute right-0 top-8 w-40 rounded-lg border border-edge bg-elevated shadow-2xl z-40 p-1 space-y-0.5"
            role="menu"
            tabindex="-1"
            onclick={(e) => e.stopPropagation()}
            onkeydown={(e) => e.key === 'Escape' && (isExportMenuOpen = false)}
          >
            {#each [
              ['csv', 'CSV (.csv)'],
              ['xlsx', 'Excel (.xlsx)'],
              ['json', 'JSON (.json)'],
              ['sql', 'SQL Dump (.sql)'],
            ] as [fmt, label]}
              <button
                class="w-full text-left px-2.5 py-1.5 rounded text-fg hover:bg-hover transition-colors"
                onclick={() => exportTable(fmt as 'csv' | 'json' | 'sql' | 'xlsx')}
              >
                {label}
              </button>
            {/each}
            {#if filterText}
              <div class="px-2.5 pb-1 text-[10px] text-faint font-mono">{t('grid.filtered_note', { filter: filterText })}</div>
            {/if}
            <div class="border-t border-edge my-1"></div>
            <button
              class="w-full text-left px-2.5 py-1.5 rounded text-muted hover:bg-hover flex items-center gap-1.5"
              onclick={openExportsFolder}
            >
              <FolderOpen class="w-3 h-3" /> {t('grid.open_exports')}
            </button>
          </div>
        {/if}
      </div>

      {#if selectedRows.size === 1}
        <button
          class="flex items-center gap-1 px-2.5 py-1 rounded-md bg-elevated hover:bg-hover border border-edge text-fg transition-colors"
          onclick={toggleRowDetail}
          title={t('grid.row_detail_hint')}
          aria-pressed={!!detailDrawerRow}
        >
          <PanelRight class="w-3.5 h-3.5 text-muted" />
          <span class="max-[1100px]:hidden">{t('grid.row_detail')}</span>
        </button>
      {/if}

      {#if selectedRows.size > 0}
        <!-- Bulk Edit Button -->
        <button
          class="flex items-center gap-1 px-2.5 py-1 rounded-md bg-warn-bg hover:opacity-90 text-warn border border-warn-edge transition-colors disabled:opacity-40"
          onclick={() => {
            if (tableData && tableData.columns.length > 0) {
              bulkEditColumn = tableData.columns[0];
            }
            bulkEditValue = '';
            bulkEditIsNull = false;
            isBulkEditOpen = true;
          }}
          title={hasPk ? t('grid.bulk_edit_hint') : t('grid.no_pk')}
          disabled={!hasPk}
        >
          <Edit3 class="w-3.5 h-3.5" />
          <span>{t('grid.bulk_edit', { count: selectedRows.size })}</span>
        </button>

        <button
          class="flex items-center gap-1 px-2.5 py-1 rounded-md bg-err-bg hover:opacity-90 text-err border border-err-edge transition-colors disabled:opacity-40"
          onclick={markDeleteSelected}
          title={hasPk ? t('grid.delete_hint') : t('grid.no_pk')}
          disabled={!hasPk}
        >
          <Trash2 class="w-3.5 h-3.5" />
          <span>{t('grid.delete_rows', { count: selectedRows.size })}</span>
        </button>
      {/if}

    </div>
  </div>

  <!-- Data Grid Area -->
  <div bind:this={gridArea} class="flex-1 min-h-0 overflow-auto bg-app relative">
    {#if loading && tableData}
      <!-- Page-change progress bar: keeps current rows visible while fetching -->
      <div class="absolute top-0 left-0 right-0 h-0.5 z-20 overflow-hidden">
        <div class="h-full w-1/3 bg-accent animate-[slide_1s_ease-in-out_infinite]" style="animation-name: datagrid-slide"></div>
      </div>
    {/if}
    {#if loading && !tableData}
      <!-- Loading skeleton: shimmer rows shaped like the grid -->
      {@const skelCols = Math.max(4, schema.length || 6)}
      <div class="w-full font-mono text-xs animate-pulse" role="status" aria-label={t('grid.loading')}>
        <div class="flex border-b border-edge bg-panel">
          <div class="w-10 px-2 py-2"></div>
          {#each Array(skelCols) as _}
            <div class="flex-1 px-3 py-2"><div class="h-2.5 w-2/3 rounded bg-elevated"></div></div>
          {/each}
        </div>
        {#each Array(18) as _, r}
          <div class="flex border-b border-edge">
            <div class="w-10 px-2 py-2"></div>
            {#each Array(skelCols) as _, c}
              <div class="flex-1 px-3 py-2">
                <div
                  class={`h-2.5 rounded ${r % 2 === 0 ? 'bg-subtle' : 'bg-elevated'}`}
                  style={`width: ${45 + ((r * 7 + c * 13) % 45)}%`}
                ></div>
              </div>
            {/each}
          </div>
        {/each}
      </div>
    {:else if !tableData || tableData.columns.length === 0}
      <div class="p-12 flex flex-col items-center justify-center text-center gap-3 text-faint">
        <div class="w-10 h-10 rounded-xl bg-elevated border border-edge flex items-center justify-center text-muted">
          <Table class="w-5 h-5" />
        </div>
        <div class="text-xs font-medium text-fg2">{t('grid.empty')}</div>
      </div>
    {:else}
      <table class="w-full text-left border-collapse font-mono text-xs">
        <!-- Table Header -->
        <thead class="sticky top-0 bg-panel border-b border-edge text-muted z-10">
          <tr>
            <th class="w-10 p-0 border-r border-edge">
              <label class="flex items-center justify-center h-8 px-2 cursor-pointer">
              <input
                type="checkbox"
                aria-label={t('grid.select_all')}
                checked={selectedRows.size === tableData.rows.length && tableData.rows.length > 0}
                onchange={(e) => {
                  selectedRows.clear();
                  if ((e.target as HTMLInputElement).checked) {
                    for (let i = 0; i < tableData!.rows.length; i++) {
                      selectedRows.add(i);
                    }
                  }
                }}
                class="rounded bg-elevated border-strong accent-accent"
              />
              </label>
            </th>
            {#each tableData.columns as col, colIdx (col)}
              {@const isPk = primaryKeys.includes(col)}
              <th
                class="p-0 border-r border-edge"
                aria-sort={sortBy === col ? (sortDir === 'ASC' ? 'ascending' : 'descending') : 'none'}
              >
                <button
                  type="button"
                  class={`w-full h-8 px-3 flex items-center gap-1 hover:bg-hover ${
                    isNumericType(tableData.column_types[colIdx]) ? 'justify-end' : 'justify-between'
                  }`}
                  title={`${col} ${tableData.column_types[colIdx] ?? ''}`.trim()}
                  onclick={() => toggleSort(col)}
                >
                  <div class="flex items-center gap-1.5 truncate">
                    {#if isPk}
                      <span title={t('grid.pk')} class="inline-flex">
                        <KeyRound class="w-3 h-3 text-warn shrink-0" />
                      </span>
                    {/if}
                    <span class={isPk ? 'text-warn font-semibold' : 'text-fg font-medium'}>
                      {col}
                    </span>
                  </div>
                  {#if sortBy === col}
                    <span class="text-accent text-[11px]">{sortDir === 'ASC' ? '▲' : '▼'}</span>
                  {/if}
                </button>
              </th>
            {/each}
          </tr>
        </thead>

        <!-- Table Body -->
        <tbody>
          <!-- 1. Staged Inserts -->
          {#each staged.inserts as newRow, i}
            <tr data-staged-insert class="bg-ok-bg text-ok border-b border-ok-edge font-medium">
              <td class="px-2 py-1 border-r border-edge text-center text-[11px]">
                <button
                  class="p-1.5 rounded hover:bg-err-bg text-ok hover:text-err transition-colors"
                  onclick={() => workspace.removeStagedInsert(tableName, i)}
                  title={t('grid.remove_staged_row')}
                  aria-label={t('grid.remove_staged_row')}
                >
                  <X class="w-3 h-3" />
                </button>
              </td>
              {#each tableData.columns as col}
                {@const isNullVal = newRow[col] === null}
                {@const colMeta = schemaByName.get(col)}
                <td class="px-3 py-1 border-r border-ok-edge truncate">
                  <div class="flex items-center gap-1">
                    <input
                      type="text"
                      value={isNullVal ? '' : newRow[col] ?? ''}
                      oninput={(e) => {
                        newRow[col] = (e.target as HTMLInputElement).value;
                      }}
                      onblur={() => commitStagedInsertCell(newRow, col)}
                      placeholder={isNullVal ? 'NULL' : t('grid.auto')}
                      class={`flex-1 min-w-0 bg-transparent focus:outline-none ${
                        isNullVal ? 'placeholder-faint italic' : 'text-fg placeholder-faint'
                      }`}
                    />
                    {#if !colMeta || colMeta.is_nullable}
                      <button
                        type="button"
                        onmousedown={(e) => e.preventDefault()}
                        onclick={() => {
                          newRow[col] = isNullVal ? '' : null;
                        }}
                        class={`px-1 py-0.5 rounded text-[10px] font-mono border shrink-0 transition-colors ${
                          isNullVal
                            ? 'bg-accent-soft border-accent-edge text-accent font-bold'
                            : 'bg-elevated border-edge text-faint hover:text-fg'
                        }`}
                        title={t('grid.set_null')}
                      >
                        NULL
                      </button>
                    {/if}
                  </div>
                </td>
              {/each}
            </tr>
          {/each}

          <!-- 2. Existing Database Rows -->
          {#each tableData.rows as row, rowIdx (rowIdx)}
            {@const pkVals = hasPk ? getPkValues(row) : null}
            {@const pkStr = pkVals ? canonicalJson(pkVals) : null}
            {@const updateEntry = pkStr ? staged.updates.find((u) => canonicalJson(u.pk) === pkStr) : undefined}
            {@const isUpdated = !!updateEntry}
            {@const isDeleted = pkStr ? staged.deletes.some((d) => canonicalJson(d) === pkStr) : false}
            {@const isSelected = selectedRows.has(rowIdx)}

            <tr
              class={`border-b border-edge transition-colors ${
                isDeleted
                  ? 'bg-err-bg text-err line-through'
                  : isUpdated
                  ? 'bg-warn-bg text-warn'
                  : isSelected
                  ? 'bg-accent-soft text-fg'
                  : rowIdx % 2 === 0
                  ? 'bg-app hover:bg-hover'
                  : 'bg-subtle hover:bg-hover'
              }`}
              onclick={() => {
                if (selectedRows.has(rowIdx)) {
                  selectedRows.delete(rowIdx);
                } else {
                  selectedRows.add(rowIdx);
                }
              }}
            >
              <!-- Row Selection Checkbox -->
              <td class="p-0 border-r border-edge" onclick={(e) => e.stopPropagation()}>
                <label class="flex items-center justify-center h-7 px-2 cursor-pointer">
                <input
                  type="checkbox"
                  aria-label={t('grid.select_row', { row: offset + rowIdx + 1 })}
                  checked={isSelected}
                  onchange={(e) => {
                    if ((e.target as HTMLInputElement).checked) {
                      selectedRows.add(rowIdx);
                    } else {
                      selectedRows.delete(rowIdx);
                    }
                  }}
                  class="rounded bg-elevated border-strong accent-accent"
                />
                </label>
              </td>

              <!-- Cells -->
              {#each tableData.columns as col, colIdx (col)}
                {@const cellVal = row[colIdx]}
                {@const hasModified = updateEntry ? Object.prototype.hasOwnProperty.call(updateEntry.fields, col) : false}
                {@const modifiedVal = hasModified ? updateEntry!.fields[col] : undefined}
                {@const displayVal = hasModified ? modifiedVal : cellVal}
                {@const isEditing = editingCell?.rowIndex === rowIdx && editingCell?.colName === col}
                {@const colMeta = schemaByName.get(col)}

                <td
                  class={`px-3 py-1.5 border-r border-edge truncate max-w-[280px] cursor-cell ${
                    hasModified ? 'bg-warn-bg text-warn font-semibold' : ''
                  } ${isNumericType(tableData.column_types[colIdx]) ? 'text-right' : ''}`}
                  title={isEditing || displayVal === null || displayVal === undefined
                    ? undefined
                    : formatCellForDisplay(displayVal)}
                  ondblclick={(e) => {
                    e.stopPropagation();
                    startEdit(rowIdx, col, displayVal, cellVal);
                  }}
                >
                  {#if isEditing}
                    <div class="flex items-center gap-1">
                      <input
                        type="text"
                        bind:value={editValue}
                        placeholder={editIsNull ? 'NULL' : ''}
                        onclick={(e) => e.stopPropagation()}
                        oninput={() => {
                          editIsNull = false;
                        }}
                        onkeydown={(e) => {
                          if (e.key === 'Enter') {
                            e.stopPropagation();
                            saveCellEdit(row);
                          } else if (e.key === 'Escape') {
                            e.stopPropagation();
                            editingCell = null;
                          }
                        }}
                        onblur={() => saveCellEdit(row)}
                        use:focusOnMount
                        class="flex-1 min-w-0 bg-panel border border-accent text-fg px-1 py-0.5 rounded focus:outline-none text-xs"
                      />
                      {#if !colMeta || colMeta.is_nullable}
                        <button
                          type="button"
                          onmousedown={(e) => e.preventDefault()}
                          onclick={(e) => {
                            e.stopPropagation();
                            editIsNull = !editIsNull;
                            if (editIsNull) editValue = '';
                          }}
                          class={`px-1 py-0.5 rounded text-[10px] font-mono border shrink-0 transition-colors ${
                            editIsNull
                              ? 'bg-accent-soft border-accent-edge text-accent font-bold'
                              : 'bg-elevated border-edge text-faint hover:text-fg'
                          }`}
                          title={t('grid.set_null')}
                        >
                          NULL
                        </button>
                      {/if}
                    </div>
                  {:else if displayVal === null || displayVal === undefined}
                    <span class="text-faint">NULL</span>
                  {:else if typeof displayVal === 'boolean'}
                    <span class={displayVal ? 'text-ok' : 'text-muted'}>
                      {displayVal ? 'true' : 'false'}
                    </span>
                  {:else}
                    <span class="truncate">{formatCellForDisplay(displayVal)}</span>
                  {/if}
                </td>
              {/each}
            </tr>
          {/each}
        </tbody>
      </table>
      {#if tableData.rows.length === 0 && staged.inserts.length === 0}
        <div class="sticky left-0 p-10 flex flex-col items-center text-center gap-3 text-muted">
          <div>{filterText ? t('grid.empty_filtered') : t('grid.empty')}</div>
          <button
            class="px-2.5 py-1.5 rounded-md bg-elevated hover:bg-hover border border-edge text-fg2 font-medium"
            onclick={filterText ? clearFilter : addNewRow}
          >
            {filterText ? t('grid.clear_filter') : t('grid.add_row')}
          </button>
        </div>
      {/if}
    {/if}
  </div>

  <!-- Pending changes bar: sits between grid and status bar so it never covers rows or paging -->
  {#if totalStaged > 0}
    <div class="h-11 shrink-0 bg-panel border-t border-warn-edge px-3 flex items-center justify-between gap-4 whitespace-nowrap">
      <div class="flex items-center gap-2 min-w-0">
        <span class="w-2 h-2 shrink-0 rounded-full bg-warn animate-pulse"></span>
        <span class="font-semibold text-fg">
          {t('grid.pending_changes', { count: totalStaged })}
        </span>
        <span class="text-[11px] font-mono text-muted truncate">
          {t('grid.pending_breakdown', { inserts: staged.inserts.length, updates: staged.updates.length, deletes: staged.deletes.length })}
        </span>
      </div>

      <div class="flex items-center gap-2 shrink-0">
        <button
          class="px-2.5 py-1 rounded-md bg-elevated hover:bg-hover border border-edge text-fg2 transition-colors flex items-center gap-1"
          onclick={requestDiscard}
          title={t('grid.discard_hint')}
        >
          <RotateCcw class="w-3.5 h-3.5" />
          <span>{t('common.discard')}</span>
        </button>

        <button
          class="px-3 py-1 rounded-md bg-accent-soft hover:opacity-90 text-accent border border-accent-edge transition-colors flex items-center gap-1 font-medium"
          onclick={requestPreviewStaged}
          title={t('grid.review_hint')}
        >
          <Code class="w-3.5 h-3.5" />
          <span>{t('grid.review')}</span>
        </button>

        <button
          class="px-3.5 py-1 rounded-md bg-accent-strong hover:opacity-95 text-white font-semibold transition-colors flex items-center gap-1"
          onclick={requestCommitStaged}
          title={t('grid.commit_hint')}
        >
          <Save class="w-3.5 h-3.5" />
          <span>{t('grid.commit')}</span>
        </button>
      </div>
    </div>
  {/if}

  <!-- Status bar: pagination -->
  {#if tableData}
    <div class="h-9 shrink-0 border-t border-edge bg-panel flex items-center justify-between gap-3 whitespace-nowrap px-3 text-[11px] font-mono text-faint">
      <div class="flex items-center gap-3 min-w-0">
        <span class="text-muted">{t('common.rows', { count: tableData.total_rows.toLocaleString() })}</span>
        {#if filterText}
          <span class="px-1.5 py-0.5 rounded bg-warn-bg border border-warn-edge text-warn truncate max-w-[220px]" title={`WHERE ${filterText}`}>
            {t('grid.filtered')}: {filterText}
          </span>
        {/if}
        {#if loading}
          <span class="text-accent flex items-center gap-1.5">
            <span class="w-1.5 h-1.5 rounded-full bg-accent animate-pulse inline-block"></span>
            {t('grid.loading')}
          </span>
        {:else if hasPk && tableData.rows.length > 0}
          <span class="font-sans truncate">{t('grid.edit_tip')}</span>
        {/if}
      </div>

      <div class="flex items-center gap-1">
        <select
          class="bg-app border border-edge rounded px-1.5 py-0.5 text-fg2 focus:outline-none focus:border-accent"
          title={t('grid.rows_per_page')}
          aria-label={t('grid.rows_per_page')}
          value={limit}
          onchange={(e) => setLimit(Number((e.target as HTMLSelectElement).value))}
        >
          {#each [50, 100, 250, 500, 1000] as n}
            <option value={n}>{n}</option>
          {/each}
        </select>

        <button
          class="p-1.5 rounded hover:bg-hover disabled:opacity-30"
          disabled={currentPage <= 1 || loading}
          onclick={() => goToPage(1)}
          title={t('grid.first_page')}
          aria-label={t('grid.first_page')}
        >
          <ChevronsLeft class="w-3.5 h-3.5" />
        </button>
        <button
          class="p-1.5 rounded hover:bg-hover disabled:opacity-30"
          disabled={currentPage <= 1 || loading}
          onclick={() => goToPage(currentPage - 1)}
          title={t('grid.prev_page')}
          aria-label={t('grid.prev_page')}
        >
          <ChevronLeft class="w-3.5 h-3.5" />
        </button>
        <span class="px-1 text-muted">{t('grid.page_of', { page: currentPage, total: totalPages })}</span>
        <button
          class="p-1.5 rounded hover:bg-hover disabled:opacity-30"
          disabled={currentPage >= totalPages || loading}
          onclick={() => goToPage(currentPage + 1)}
          title={t('grid.next_page')}
          aria-label={t('grid.next_page')}
        >
          <ChevronRight class="w-3.5 h-3.5" />
        </button>
        <button
          class="p-1.5 rounded hover:bg-hover disabled:opacity-30"
          disabled={currentPage >= totalPages || loading}
          onclick={() => goToPage(totalPages)}
          title={t('grid.last_page')}
          aria-label={t('grid.last_page')}
        >
          <ChevronsRight class="w-3.5 h-3.5" />
        </button>
      </div>
    </div>
  {/if}

  <!-- Row Detail Drawer (Spacebar) -->
  {#if detailDrawerRow && tableData}
    <div class="absolute right-0 top-10 bottom-0 w-80 max-w-full bg-panel border-l border-edge shadow-2xl flex flex-col z-30">
      <div class="h-10 border-b border-edge px-3 flex items-center justify-between text-fg font-semibold">
        <span>{t('grid.row_detail')}</span>
        <button
          class="p-1.5 rounded hover:bg-hover"
          onclick={() => (detailDrawerRow = null)}
          aria-label={t('common.close')}
        >
          <X class="w-4 h-4 text-muted" />
        </button>
      </div>
      <div class="flex-1 overflow-y-auto p-3 space-y-3">
        {#each tableData.columns as col, i}
          <div class="space-y-1">
            <div class="text-[11px] text-muted font-medium uppercase tracking-wider block">{col}</div>
            <div class="p-2 rounded bg-app border border-edge text-fg font-mono text-xs break-all select-text">
              {formatCellForDisplay(detailDrawerRow[i])}
            </div>
          </div>
        {/each}
      </div>
      <!-- Row actions (Workbench-style: copy row as INSERT / JSON) -->
      <div class="p-3 border-t border-edge flex gap-2">
        <button
          class="flex-1 flex items-center justify-center gap-1.5 px-2 py-1.5 rounded-md bg-elevated hover:bg-hover border border-edge text-fg text-xs transition-colors"
          onclick={() => copyRowAs('insert')}
        >
          <Copy class="w-3 h-3 text-accent" />
          <span>{copiedKind === 'insert' ? t('common.copied') : t('grid.copy_insert')}</span>
        </button>
        <button
          class="flex-1 flex items-center justify-center gap-1.5 px-2 py-1.5 rounded-md bg-elevated hover:bg-hover border border-edge text-fg text-xs transition-colors"
          onclick={() => copyRowAs('json')}
        >
          <Copy class="w-3 h-3 text-muted" />
          <span>{copiedKind === 'json' ? t('common.copied') : t('grid.copy_json')}</span>
        </button>
      </div>
    </div>
  {/if}

  <!-- Bulk Edit Modal -->
  {#if isBulkEditOpen && tableData}
    <div class="fixed inset-0 bg-black/60 backdrop-blur-xs flex items-center justify-center z-50">
      <div
        class="w-96 bg-panel border border-edge rounded-xl shadow-2xl p-4 space-y-4"
        role="dialog"
        aria-modal="true"
        aria-label={t('grid.bulk_title', { count: selectedRows.size })}
      >
        <h3 class="font-bold text-fg text-sm">{t('grid.bulk_title', { count: selectedRows.size })}</h3>
        <p class="text-muted text-xs">
          {t('grid.bulk_desc')}
        </p>

        <div class="space-y-1.5">
          <label for="bulk-col" class="text-[11px] text-muted uppercase font-semibold block">{t('grid.bulk_column')}</label>
          <select
            id="bulk-col"
            bind:value={bulkEditColumn}
            class="w-full bg-input border border-edge rounded-md px-2.5 py-1.5 text-fg focus:outline-none focus:border-accent"
          >
            {#each tableData.columns as col}
              <option value={col}>{col}</option>
            {/each}
          </select>
        </div>

        <div class="space-y-1.5">
          <label for="bulk-val" class="text-[11px] text-muted uppercase font-semibold block">{t('grid.bulk_value')}</label>
          <input
            id="bulk-val"
            type="text"
            bind:value={bulkEditValue}
            disabled={bulkEditIsNull}
            use:focusOnMount
            placeholder={bulkEditIsNull ? 'NULL' : t('grid.bulk_value_ph')}
            class="w-full bg-input border border-edge rounded-md px-2.5 py-1.5 text-fg focus:outline-none focus:border-accent font-mono text-xs disabled:opacity-50"
          />
          <label class="flex items-center gap-1.5 text-xs text-muted cursor-pointer pt-0.5">
            <input type="checkbox" bind:checked={bulkEditIsNull} class="rounded accent-accent" />
            <span>{t('grid.bulk_set_null')}</span>
          </label>
        </div>

        <div class="flex justify-end gap-2 pt-2">
          <button
            class="px-3 py-1.5 rounded-md bg-elevated hover:bg-hover border border-edge text-fg2"
            onclick={() => (isBulkEditOpen = false)}
          >
            {t('common.cancel')}
          </button>
          <button
            class="px-4 py-1.5 rounded-md bg-accent-strong hover:opacity-95 text-white font-semibold"
            onclick={applyBulkEdit}
          >
            {t('grid.bulk_apply')}
          </button>
        </div>
      </div>
    </div>
  {/if}
</div>

<style>
  @keyframes datagrid-slide {
    0% {
      transform: translateX(-100%);
    }
    100% {
      transform: translateX(300%);
    }
  }
</style>
