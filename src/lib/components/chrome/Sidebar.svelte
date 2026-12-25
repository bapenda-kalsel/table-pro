<script lang="ts">
  import { workspace } from '$lib/stores/workspace.svelte';
  import { getLocale, t } from '$lib/i18n/i18n.svelte';
  import {
    Table,
    Eye,
    RefreshCw,
    Search,
    FileCode,
    FileUp,
    ArchiveRestore,
    Plus,
    Terminal,
    Copy,
  } from 'lucide-svelte';
  import { qi } from '$lib/utils/sql';
  import { compactCount } from '$lib/utils/format';
  import { loadPaneSize } from '$lib/utils/paneSize';
  import ResizeHandle from './ResizeHandle.svelte';
  import { toasts } from '$lib/stores/toast.svelte';

  const SIDEBAR_PANE = { key: 'sidebar', initial: 240, min: 200, max: 440 };
  let width = $state(loadPaneSize(SIDEBAR_PANE));

  let searchTerm = $state('');
  let isRegex = $state(false);

  // Right-click context menu for table rows
  let ctxMenu = $state<{ x: number; y: number; table: string } | null>(null);

  function openCtxMenu(e: MouseEvent, table: string) {
    e.preventDefault();
    e.stopPropagation();
    ctxMenu = {
      x: Math.min(e.clientX, window.innerWidth - 185),
      y: Math.min(e.clientY, window.innerHeight - 215),
      table,
    };
  }

  function runCtxAction(action: (table: string) => void) {
    if (!ctxMenu) return;
    action(ctxMenu.table);
    ctxMenu = null;
  }

  function openData(table: string) {
    workspace.activeTable = table;
    workspace.openTableTab(table);
  }

  function openInQueryEditor(table: string) {
    const dialect = workspace.activeConnection?.driver ?? 'sqlite';
    workspace.openQueryTab(`SELECT * FROM ${qi(table, dialect)} LIMIT 100;`);
  }

  function copyTableName(table: string) {
    navigator.clipboard.writeText(table).catch(() => {});
    toasts.success(t('common.copied'));
  }

  let filteredTables = $derived(
    workspace.tables.filter((tbl) => {
      if (!searchTerm) return true;
      if (isRegex) {
        try {
          const reg = new RegExp(searchTerm, 'i');
          return reg.test(tbl.name);
        } catch {
          return true;
        }
      }
      return tbl.name.toLowerCase().includes(searchTerm.toLowerCase());
    })
  );
</script>

<aside class="h-full shrink-0 bg-subtle flex flex-col text-xs select-none" style={`width: ${width}px`}>
  <!-- Sidebar Header / Search with Regex toggle -->
  <div class="p-2 border-b border-edge flex flex-col gap-1.5">
    <div class="flex items-center justify-between text-muted font-semibold uppercase tracking-wider text-[11px] px-1">
      <span class="truncate">{t('sidebar.title')}</span>
      <div class="flex items-center gap-0.5">
        <button
          class="p-1.5 rounded hover:bg-hover text-muted hover:text-accent transition-colors"
          onclick={() => (workspace.isCreateTableModalOpen = true)}
          title={t('sidebar.create_table_hint')}
          aria-label={t('sidebar.create_table_hint')}
        >
          <Plus class="w-3.5 h-3.5" />
        </button>
        <button
          class="p-1.5 rounded hover:bg-hover text-muted hover:text-fg transition-colors"
          onclick={() => (workspace.isImportCsvModalOpen = true)}
          title={t('sidebar.import_hint')}
          aria-label={t('sidebar.import_hint')}
        >
          <FileUp class="w-3.5 h-3.5" />
        </button>
        <button
          class="p-1.5 rounded hover:bg-hover text-muted hover:text-fg transition-colors"
          onclick={() => (workspace.isImportSqlModalOpen = true)}
          title={t('sidebar.restore_sql_hint')}
          aria-label={t('sidebar.restore_sql_hint')}
        >
          <ArchiveRestore class="w-3.5 h-3.5" />
        </button>
        <button
          class="p-1.5 rounded hover:bg-hover text-muted hover:text-fg transition-colors"
          onclick={() => workspace.refreshTables()}
          title={t('sidebar.refresh_hint')}
          aria-label={t('sidebar.refresh_hint')}
        >
          <RefreshCw class="w-3.5 h-3.5" />
        </button>
      </div>
    </div>

    <!-- Search input -->
    <div class="relative flex items-center">
      <Search class="w-3 h-3 absolute left-2 text-faint" />
      <input
        type="text"
        aria-label={t('sidebar.filter_placeholder')}
        placeholder={isRegex ? t('sidebar.filter_regex') : t('sidebar.filter_placeholder')}
        bind:value={searchTerm}
        class="w-full bg-input border border-edge rounded-md pl-7 pr-10 py-1.5 text-fg placeholder-faint focus:outline-none focus:border-accent transition-colors text-xs"
      />
      <!-- Regex toggle badge -->
      <button
        type="button"
        class={`absolute right-1 text-[11px] font-mono h-6 w-7 rounded border transition-colors ${
          isRegex
            ? 'bg-accent-soft text-accent border-accent-edge font-bold'
            : 'text-faint border-strong hover:text-fg2'
        }`}
        onclick={() => (isRegex = !isRegex)}
        title={t('sidebar.regex_hint')}
        aria-label={t('sidebar.regex_hint')}
        aria-pressed={isRegex}
      >
        .*
      </button>
    </div>
  </div>

  <!-- Tables List -->
  <div class="flex-1 overflow-y-auto p-1.5 space-y-0.5">
    {#if workspace.tables.length === 0}
      <div class="p-6 text-center flex flex-col items-center gap-2.5 text-faint">
        <div class="w-8 h-8 rounded-lg bg-elevated border border-edge flex items-center justify-center text-muted">
          <Table class="w-4 h-4" />
        </div>
        <div class="text-xs text-muted">
          {#if workspace.isConnected}
            {t('sidebar.no_tables')}
          {:else}
            {t('sidebar.not_connected')}
          {/if}
        </div>
        {#if workspace.isConnected}
          <button
            class="px-2.5 py-1 rounded-md bg-elevated hover:bg-hover border border-edge text-fg2 text-xs font-medium"
            onclick={() => (workspace.isCreateTableModalOpen = true)}
          >
            + {t('ct.create')}
          </button>
        {:else}
          <button
            class="px-2.5 py-1 rounded-md bg-accent-soft hover:opacity-90 border border-accent-edge text-accent text-xs font-medium"
            onclick={() => (workspace.isConnectionModalOpen = true)}
          >
            {t('conn.title')}
          </button>
        {/if}
      </div>
    {:else if filteredTables.length === 0}
      <div class="p-6 text-center text-muted">{t('sidebar.no_match')}</div>
    {:else}
      {#each filteredTables as tbl (tbl.name)}
        <div
          class={`group relative flex items-center justify-between gap-2 px-2 h-7 rounded-md cursor-pointer transition-colors ${
            workspace.activeTable === tbl.name
              ? 'bg-elevated text-fg font-medium'
              : 'hover:bg-elevated text-muted hover:text-fg'
          }`}
          onclick={() => openData(tbl.name)}
          oncontextmenu={(e) => openCtxMenu(e, tbl.name)}
          onkeydown={(e) => {
            if (e.target === e.currentTarget && e.key === 'Enter') {
              openData(tbl.name);
            }
          }}
          tabindex="0"
          role="button"
        >
          <div class="flex items-center gap-2 min-w-0">
            {#if tbl.table_type === 'view'}
              <Eye class="w-3.5 h-3.5 text-muted shrink-0" />
            {:else}
              <Table class={`w-3.5 h-3.5 shrink-0 ${workspace.activeTable === tbl.name ? 'text-accent' : 'text-muted group-hover:text-fg2'}`} />
            {/if}
            <span class="truncate" title={tbl.name}>{tbl.name}</span>
          </div>

          <div class="flex items-center shrink-0">
            {#if tbl.row_count_estimate !== undefined && tbl.row_count_estimate !== null}
              <span
                class="text-[11px] text-faint font-mono group-hover:invisible group-focus-within:invisible"
                title={tbl.row_count_estimate.toLocaleString()}
              >
                {compactCount(tbl.row_count_estimate, getLocale())}
              </span>
            {/if}

            <!-- Structure icon on hover -->
            <button
              class="absolute right-0.5 opacity-0 group-hover:opacity-100 focus-visible:opacity-100 group-focus-within:opacity-100 p-1.5 rounded hover:bg-hover text-muted hover:text-accent transition-opacity"
              title={t('sidebar.structure_hint')}
              aria-label={t('sidebar.structure_hint')}
              onclick={(e) => {
                e.stopPropagation();
                workspace.openStructureTab(tbl.name);
              }}
            >
              <FileCode class="w-3.5 h-3.5" />
            </button>
          </div>
        </div>
      {/each}
    {/if}
  </div>

  <!-- Bottom quick stats -->
  <div class="p-2 border-t border-edge text-[11px] font-mono text-faint flex justify-between items-center gap-2 bg-panel/50">
    <span class="shrink-0">{t('sidebar.object_count', { count: filteredTables.length })}</span>
    <span class="truncate" title={workspace.serverVersion}>{workspace.serverVersion || t('sidebar.default_engine')}</span>
  </div>
</aside>
<ResizeHandle bind:size={width} config={SIDEBAR_PANE} axis="x" label={t('sidebar.resize')} />

<!-- Table Context Menu -->
{#if ctxMenu}
  <div
    class="fixed min-w-44 rounded-lg border border-edge bg-elevated shadow-2xl z-50 p-1 space-y-0.5 text-xs"
    style={`left: ${ctxMenu.x}px; top: ${ctxMenu.y}px`}
    oncontextmenu={(e) => e.preventDefault()}
    role="menu"
    tabindex="-1"
  >
    <button
      class="w-full text-left px-2 py-1.5 rounded text-fg hover:bg-hover transition-colors flex items-center gap-1.5"
      onclick={() => runCtxAction(openData)}
      role="menuitem"
    >
      <Table class="w-3 h-3 text-accent" /> {t('sidebar.ctx_open')}
    </button>
    <button
      class="w-full text-left px-2 py-1.5 rounded text-fg hover:bg-hover transition-colors flex items-center gap-1.5"
      onclick={() => runCtxAction((tb) => workspace.openStructureTab(tb))}
      role="menuitem"
    >
      <FileCode class="w-3 h-3 text-muted" /> {t('sidebar.ctx_structure')}
    </button>
    <button
      class="w-full text-left px-2 py-1.5 rounded text-fg hover:bg-hover transition-colors flex items-center gap-1.5"
      onclick={() => runCtxAction(openInQueryEditor)}
      role="menuitem"
    >
      <Terminal class="w-3 h-3 text-muted" /> {t('sidebar.ctx_query')}
    </button>
    <div class="border-t border-edge my-0.5"></div>
    <button
      class="w-full text-left px-2 py-1.5 rounded text-fg hover:bg-hover transition-colors flex items-center gap-1.5"
      onclick={() => runCtxAction(copyTableName)}
      role="menuitem"
    >
      <Copy class="w-3 h-3 text-muted" /> {t('sidebar.ctx_copy')}
    </button>
    <button
      class="w-full text-left px-2 py-1.5 rounded text-fg hover:bg-hover transition-colors flex items-center gap-1.5"
      onclick={() => {
        ctxMenu = null;
        workspace.refreshTables();
      }}
      role="menuitem"
    >
      <RefreshCw class="w-3 h-3 text-muted" /> {t('sidebar.ctx_refresh')}
    </button>
  </div>
{/if}

<svelte:window
  onclick={() => (ctxMenu = null)}
  oncontextmenu={() => (ctxMenu = null)}
  onkeydown={(e) => {
    if (ctxMenu && !e.defaultPrevented && !workspace.hasOpenModal && e.key === 'Escape') {
      e.preventDefault();
      e.stopImmediatePropagation();
      ctxMenu = null;
    }
  }}
/>
