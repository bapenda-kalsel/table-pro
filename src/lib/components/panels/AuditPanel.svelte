<script lang="ts">
  import { onDestroy, untrack } from 'svelte';
  import { workspace } from '$lib/stores/workspace.svelte';
  import { api } from '$lib/api';
  import { apiErrorMessage } from '$lib/api/errors';
  import type { AuditStats, SqlLogEntry } from '$lib/types';
  import {
    ShieldCheck,
    RefreshCw,
    Download,
    Trash2,
    Search,
    Clock,
    AlertTriangle,
    Database,
    FolderOpen,
  } from 'lucide-svelte';
  import { openPath } from '@tauri-apps/plugin-opener';
  import { t } from '$lib/i18n/i18n.svelte';
  import { toasts } from '$lib/stores/toast.svelte';
  import { confirmDialog } from '$lib/stores/confirm.svelte';

  let entries = $state<SqlLogEntry[]>([]);
  let stats = $state<AuditStats | null>(null);
  let loading = $state(false);

  // Filters
  let filterText = $state('');
  let filterType = $state('');
  let errorsOnly = $state(false);
  let filterLimit = $state(500);
  let onlyCurrentConn = $state(false);

  let lastExport = $state<string | null>(null);
  let storageDegraded = $state(false);
  let loadSeq = 0;

  onDestroy(() => {
    loadSeq++;
  });

  const STATEMENT_TYPES = ['SELECT', 'INSERT', 'UPDATE', 'DELETE', 'CREATE', 'DROP', 'ALTER', 'OTHER'];

  async function load() {
    const seq = ++loadSeq;
    loading = true;
    try {
      const [nextEntries, nextStats, nextDegraded] = await Promise.all([
        api.getAuditLog({
          limit: filterLimit,
          text: filterText || undefined,
          errorsOnly: errorsOnly || undefined,
          statementType: filterType || undefined,
          connectionId: onlyCurrentConn ? workspace.activeConnection?.id : undefined,
        }),
        api.getAuditStats(),
        api.isStorageDegraded(),
      ]);
      if (seq !== loadSeq) return;
      entries = nextEntries.slice().reverse(); // newest first for display
      stats = nextStats;
      storageDegraded = nextDegraded;
    } catch (err: unknown) {
      if (seq === loadSeq) {
        toasts.error(t('audit.load_failed') + apiErrorMessage(err));
      }
    } finally {
      if (seq === loadSeq) {
        loading = false;
      }
    }
  }

  $effect(() => {
    // Load on mount and whenever active connection changes while scoped to current connection.
    const _connId = onlyCurrentConn ? workspace.activeConnection?.id : null;
    void _connId;
    untrack(() => load());
  });

  async function exportAudit(format: 'csv' | 'json') {
    try {
      lastExport = await api.exportAuditLog(format);
    } catch (err: unknown) {
      toasts.error(t('grid.export_failed') + apiErrorMessage(err));
    }
  }

  async function openExportsFolder() {
    try {
      const dir = await api.getDataDir('exports');
      await openPath(dir);
    } catch (err: unknown) {
      toasts.error(t('grid.open_exports_failed') + apiErrorMessage(err));
    }
  }

  async function clearAudit() {
    const ok = await confirmDialog.ask({
      title: t('audit.clear_confirm'),
      confirmLabel: t('confirm.clear'),
      danger: true,
    });
    if (!ok) return;
    try {
      await api.clearAuditLog();
    } catch (err: unknown) {
      toasts.error(apiErrorMessage(err));
      return;
    }
    await load();
  }

  function typeColor(t?: string): string {
    switch (t) {
      case 'SELECT': return 'text-accent';
      case 'INSERT': return 'text-ok';
      case 'UPDATE': return 'text-warn';
      case 'DELETE': return 'text-err';
      case 'CREATE':
      case 'DROP':
      case 'ALTER': return 'text-fg';
      default: return 'text-muted';
    }
  }

  function envBadge(env?: string): string {
    switch (env) {
      case 'production': return 'bg-err-bg text-err border-err-edge';
      case 'staging': return 'bg-warn-bg text-warn border-warn-edge';
      default: return 'bg-ok-bg text-ok border-ok-edge';
    }
  }
</script>

<div class="flex-1 flex flex-col h-full bg-app text-xs select-none overflow-hidden">
  <!-- Header -->
  <div class="h-10 border-b border-edge bg-panel flex items-center justify-between px-4">
    <div class="flex items-center gap-2 font-semibold text-fg">
      <ShieldCheck class="w-4 h-4 text-accent" />
      <span>{t('audit.title')}</span>
      <span class="text-[11px] text-faint font-mono truncate">{t('audit.subtitle')}</span>
    </div>
    <div class="flex items-center gap-1.5">
      <button
        class="flex items-center gap-1 px-2 py-1 rounded-md bg-elevated hover:bg-hover border border-edge text-fg2 transition-colors"
        onclick={load}
        title={t('common.refresh')}
        aria-label={t('common.refresh')}
      >
        <RefreshCw class="w-3.5 h-3.5" />
      </button>
      <button
        class="flex items-center gap-1 px-2.5 py-1 rounded-md bg-elevated hover:bg-hover border border-edge text-fg2 transition-colors"
        onclick={() => exportAudit('csv')}
        title={t('audit.export_csv_hint')}
      >
        <Download class="w-3.5 h-3.5 text-muted" /><span>CSV</span>
      </button>
      <button
        class="flex items-center gap-1 px-2.5 py-1 rounded-md bg-elevated hover:bg-hover border border-edge text-fg2 transition-colors"
        onclick={() => exportAudit('json')}
        title={t('audit.export_json_hint')}
      >
        <Download class="w-3.5 h-3.5 text-muted" /><span>JSON</span>
      </button>
      <button
        class="flex items-center gap-1 px-2 py-1 rounded-md bg-elevated hover:bg-hover border border-edge text-fg2 transition-colors"
        onclick={openExportsFolder}
        title={t('audit.open_exports')}
        aria-label={t('audit.open_exports')}
      >
        <FolderOpen class="w-3.5 h-3.5" />
      </button>
      <button
        class="flex items-center gap-1 px-2 py-1 rounded-md bg-err-bg hover:opacity-90 text-err border border-err-edge transition-colors"
        onclick={clearAudit}
        title={t('audit.clear_hint')}
        aria-label={t('audit.clear_hint')}
      >
        <Trash2 class="w-3.5 h-3.5" />
      </button>
    </div>
  </div>

  {#if storageDegraded}
    <div class="px-4 py-1.5 bg-warn-bg border-b border-warn-edge text-warn flex items-center gap-2">
      <AlertTriangle class="w-3.5 h-3.5 shrink-0" />
      <span>{t('audit.degraded')}</span>
    </div>
  {/if}

  <!-- Stats strip -->
  {#if stats}
    <div class="grid grid-cols-5 gap-2 p-3 border-b border-edge bg-subtle">
      <div class="rounded-lg border border-edge bg-panel p-2.5">
        <div class="text-[11px] uppercase tracking-wider text-faint">{t('audit.stat_total')}</div>
        <div class="text-lg font-bold text-fg font-mono">{stats.total.toLocaleString()}</div>
      </div>
      <div class="rounded-lg border border-edge bg-panel p-2.5">
        <div class="text-[11px] uppercase tracking-wider text-faint">{t('audit.stat_errors')}</div>
        <div class={`text-lg font-bold font-mono ${stats.error_count > 0 ? 'text-err' : 'text-fg'}`}>
          {stats.error_count}
        </div>
      </div>
      <div class="rounded-lg border border-edge bg-panel p-2.5">
        <div class="text-[11px] uppercase tracking-wider text-faint">{t('audit.stat_avg')}</div>
        <div class="text-lg font-bold text-fg font-mono">{stats.avg_duration_ms.toFixed(1)}ms</div>
      </div>
      <div class="rounded-lg border border-edge bg-panel p-2.5">
        <div class="text-[11px] uppercase tracking-wider text-faint">{t('audit.stat_slowest')}</div>
        <div class="text-lg font-bold text-warn font-mono">{stats.max_duration_ms.toFixed(1)}ms</div>
      </div>
      <div class="rounded-lg border border-edge bg-panel p-2.5 overflow-hidden">
        <div class="text-[11px] uppercase tracking-wider text-faint">{t('audit.stat_types')}</div>
        <div class="flex flex-wrap gap-x-2 gap-y-0.5 mt-1 font-mono text-[11px]">
          {#each Object.entries(stats.by_statement_type).sort((a, b) => b[1] - a[1]).slice(0, 6) as [t, n]}
            <span class={typeColor(t)}>{t}:{n}</span>
          {/each}
        </div>
      </div>
    </div>
  {/if}

  <!-- Filter bar -->
  <div class="h-10 border-b border-edge bg-panel flex items-center gap-2 px-3">
    <div class="relative flex items-center flex-1 min-w-24 max-w-md">
      <Search class="w-3 h-3 absolute left-2 text-faint" />
      <input
        type="text"
        aria-label={t('audit.filter_ph')}
        placeholder={t('audit.filter_ph')}
        bind:value={filterText}
        onkeydown={(e) => e.key === 'Enter' && load()}
        class="w-full bg-input border border-edge rounded-md pl-7 pr-2 py-1 text-fg placeholder-faint focus:outline-none focus:border-accent text-xs font-mono"
      />
    </div>
    <select
      aria-label={t('audit.stat_types')}
      bind:value={filterType}
      onchange={load}
      class="bg-input border border-edge rounded-md px-2 py-1 text-fg2 focus:outline-none focus:border-accent text-xs"
    >
      <option value="">{t('audit.all_types')}</option>
      {#each STATEMENT_TYPES as t}
        <option value={t}>{t}</option>
      {/each}
    </select>
    <label class="flex items-center gap-1.5 h-7 shrink-0 whitespace-nowrap text-muted cursor-pointer">
      <input type="checkbox" bind:checked={errorsOnly} onchange={load} class="rounded bg-elevated border-strong accent-accent" />
      <span>{t('audit.errors_only')}</span>
    </label>
    <label class="flex items-center gap-1.5 h-7 shrink-0 whitespace-nowrap text-muted cursor-pointer">
      <input type="checkbox" bind:checked={onlyCurrentConn} onchange={load} class="rounded bg-elevated border-strong accent-accent" />
      <span>{t('audit.this_conn')}</span>
    </label>
    <select
      aria-label={t('audit.last', { count: filterLimit })}
      bind:value={filterLimit}
      onchange={load}
      class="bg-input border border-edge rounded-md px-2 py-1 text-fg2 focus:outline-none text-xs"
    >
      <option value={100}>{t('audit.last', { count: 100 })}</option>
      <option value={500}>{t('audit.last', { count: 500 })}</option>
      <option value={2000}>{t('audit.last', { count: 2000 })}</option>
    </select>
    <button class="px-2.5 py-1 rounded-md bg-elevated hover:bg-hover border border-edge text-fg2" onclick={load}>{t('common.apply')}</button>
  </div>

  {#if lastExport}
    <div class="px-3 py-1.5 bg-ok-bg border-b border-ok-edge text-ok text-xs font-mono flex items-center gap-2">
      <Download class="w-3 h-3" /> {t('audit.exported', { path: lastExport })}
      <button class="underline" onclick={() => (lastExport = null)}>{t('common.dismiss')}</button>
    </div>
  {/if}

  <!-- Entries -->
  <div class="flex-1 overflow-y-auto p-2 space-y-1 font-mono text-xs">
    {#if loading}
      <!-- Layout-matched skeletal loader -->
      <div class="space-y-1.5 animate-pulse p-1" role="status" aria-label={t('audit.loading')}>
        {#each Array(10) as _, i}
          <div class="flex items-center gap-3 p-2.5 rounded border border-edge bg-subtle">
            <div class="h-2.5 w-28 rounded bg-elevated"></div>
            <div class="h-2.5 w-14 rounded bg-elevated"></div>
            <div class="h-2.5 w-14 rounded bg-elevated"></div>
            <div class="h-2.5 rounded bg-elevated flex-1" style={`max-width: ${40 + ((i * 19) % 45)}%`}></div>
          </div>
        {/each}
      </div>
    {:else if entries.length === 0}
      <div class="p-10 flex flex-col items-center justify-center text-center gap-2 text-faint font-sans">
        <div class="w-9 h-9 rounded-lg bg-elevated border border-edge flex items-center justify-center text-muted">
          <ShieldCheck class="w-4 h-4" />
        </div>
        <div class="text-xs text-muted">{t('audit.empty')}</div>
      </div>
    {:else}
      {#each entries as e (e.id)}
        <div
          class={`flex items-start justify-between gap-2 p-2 rounded border transition-colors ${
            e.is_error
              ? 'bg-err-bg border-err-edge'
              : 'bg-subtle border-edge hover:bg-hover'
          }`}
        >
          <div class="flex items-start gap-2.5 overflow-hidden">
            <span class="text-faint shrink-0 text-[11px] w-[158px] whitespace-nowrap">{e.timestamp}</span>
            <span class={`shrink-0 font-bold w-[58px] ${typeColor(e.statement_type)}`}>{e.statement_type ?? '-'}</span>
            <div class="flex items-center gap-1 text-accent shrink-0 text-[11px] w-[78px]">
              <Clock class="w-2.5 h-2.5" /><span>{e.duration_ms.toFixed(1)}ms</span>
            </div>
            <div class="min-w-0 overflow-hidden">
              <div class="truncate select-text text-fg" title={e.query}>{e.query}</div>
              <div class="flex items-center gap-2 text-[11px] text-faint whitespace-nowrap">
                {#if e.connection_name}
                  <span class="flex items-center gap-1"><Database class="w-2.5 h-2.5" />{e.connection_name}</span>
                {/if}
                {#if e.environment}
                  <span class={`px-1 rounded border text-[10px] uppercase ${envBadge(e.environment)}`}>{e.environment}</span>
                {/if}
                {#if e.affected_rows !== undefined && e.affected_rows !== null}
                  <span>{t('common.rows', { count: e.affected_rows })}</span>
                {/if}
              </div>
              {#if e.error_message}
                <div class="text-err text-[11px] whitespace-normal break-words select-text">{e.error_message}</div>
              {/if}
            </div>
          </div>
          {#if e.is_error}
            <AlertTriangle class="w-3.5 h-3.5 text-err shrink-0 mt-0.5" />
          {/if}
        </div>
      {/each}
    {/if}
  </div>
</div>
