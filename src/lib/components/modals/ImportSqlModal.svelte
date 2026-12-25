<script lang="ts">
  import { onDestroy } from 'svelte';
  import { workspace } from '$lib/stores/workspace.svelte';
  import { confirmDialog } from '$lib/stores/confirm.svelte';
  import { api } from '$lib/api';
  import { isTauri } from '$lib/api/client';
  import { isApprovalCancelled, withProdGuard } from '$lib/api/approval';
  import { apiErrorMessage } from '$lib/api/errors';
  import { ArchiveRestore, X, FileText, CheckCircle2, AlertTriangle } from 'lucide-svelte';
  import { open } from '@tauri-apps/plugin-dialog';
  import { listen } from '@tauri-apps/api/event';
  import { t } from '$lib/i18n/i18n.svelte';
  import { focusOnMount } from '$lib/utils/actions';
  import type { RestoreReport } from '$lib/types';

  let filePath = $state('');
  let isRestoring = $state(false);
  let report = $state<RestoreReport | null>(null);
  let errorMsg = $state<string | null>(null);
  let progress = $state<{ pct: number; statements: number } | null>(null);

  let runSeq = 0;
  let activeUnlisten: (() => void) | null = null;
  let lastConnId = $state<string | null>(null);

  // Reset modal output when the active connection changes (unless a restore is running).
  $effect(() => {
    const connId = workspace.activeConnection?.id ?? null;
    if (connId !== lastConnId) {
      lastConnId = connId;
      if (!isRestoring) {
        filePath = '';
        report = null;
        errorMsg = null;
      }
    }
  });

  onDestroy(() => {
    activeUnlisten?.();
    activeUnlisten = null;
  });

  async function pickFile() {
    if (isRestoring) return;
    if (!isTauri) {
      filePath = '/mock/path/adminer-dump.sql.gz';
      return;
    }
    const selected = await open({
      title: t('isql.pick_title'),
      multiple: false,
      filters: [{ name: 'SQL Dump', extensions: ['sql', 'gz'] }],
    });
    if (typeof selected === 'string') {
      filePath = selected;
    }
  }

  async function runRestore() {
    const connId = workspace.activeConnection?.id;
    const targetFile = filePath.trim();
    if (!connId || !targetFile || isRestoring) return;

    const seq = ++runSeq;
    const epoch = workspace.sessionEpoch;
    isRestoring = true;
    report = null;
    errorMsg = null;
    progress = isTauri ? { pct: 0, statements: 0 } : null;

    // Correlates this restore's `restore-progress` events.
    const requestId = crypto.randomUUID();
    let unlisten: (() => void) | undefined;
    let restored = false;

    try {
      if (isTauri) {
        unlisten = await listen<{
          request_id: string;
          bytes_done: number;
          bytes_total: number;
          statements: number;
        }>('restore-progress', (e) => {
          if (seq !== runSeq) return;
          const p = e.payload;
          if (p.request_id !== requestId) return;
          progress = {
            pct: p.bytes_total ? Math.min(100, (p.bytes_done / p.bytes_total) * 100) : 0,
            statements: p.statements,
          };
        });
        activeUnlisten = unlisten;
      }

      const res = await withProdGuard((tok) =>
        api.restoreSql(connId, targetFile, requestId, tok)
      );
      restored = true;

      if (seq !== runSeq || epoch !== workspace.sessionEpoch) return;
      report = res;
      workspace.bumpTableDataVersion();
    } catch (err: unknown) {
      if (isApprovalCancelled(err)) return;
      if (seq === runSeq && epoch === workspace.sessionEpoch) {
        errorMsg = apiErrorMessage(err);
      }
    } finally {
      if (seq === runSeq) {
        isRestoring = false;
        progress = null;
      }
      unlisten?.();
      if (activeUnlisten === unlisten) {
        activeUnlisten = null;
      }
    }

    if (restored && epoch === workspace.sessionEpoch) {
      await workspace.refreshAfterMutation({ tables: true, schema: true, logs: true });
    }
  }

  function close() {
    if (isRestoring) return;
    workspace.isImportSqlModalOpen = false;
    filePath = '';
    report = null;
    errorMsg = null;
  }

  function handleKeyDown(e: KeyboardEvent) {
    if (workspace.isImportSqlModalOpen && !confirmDialog.current && !e.defaultPrevented && e.key === 'Escape') {
      e.preventDefault();
      e.stopImmediatePropagation();
      close();
    }
  }
</script>

<svelte:window onkeydown={handleKeyDown} />

{#if workspace.isImportSqlModalOpen}
  <div class="fixed inset-0 bg-black/60 backdrop-blur-xs flex items-center justify-center z-50 p-4">
    <div
      class="w-[520px] max-h-full bg-panel border border-edge rounded-xl shadow-2xl flex flex-col text-xs overflow-hidden select-none"
      role="dialog"
      aria-modal="true"
      aria-label={t('isql.title')}
    >
      <!-- Header -->
      <div class="p-4 border-b border-edge flex items-center justify-between bg-subtle">
        <div class="flex items-center gap-2.5">
          <div class="p-1.5 rounded-md bg-accent-soft border border-accent-edge text-accent">
            <ArchiveRestore class="w-4 h-4" />
          </div>
          <div>
            <h3 class="font-bold text-fg text-sm">{t('isql.title')}</h3>
            <p class="text-muted text-xs">{t('isql.subtitle')}</p>
          </div>
        </div>
        <button
          class="p-1.5 rounded hover:bg-hover text-muted hover:text-fg disabled:opacity-40"
          onclick={close}
          disabled={isRestoring}
          aria-label={t('common.close')}
        >
          <X class="w-4 h-4" />
        </button>
      </div>

      <!-- Body -->
      <div class="flex-1 min-h-0 overflow-y-auto p-4 space-y-4">
        <div class="space-y-1.5">
          <label for="isql-file" class="text-[11px] text-muted uppercase font-semibold block">{t('isql.file')}</label>
          <div class="flex gap-2">
            <input
              id="isql-file"
              type="text"
              bind:value={filePath}
              disabled={isRestoring}
              use:focusOnMount
              placeholder="/path/to/adminer-dump.sql | .sql.gz"
              class="flex-1 bg-input border border-edge rounded-md px-3 py-1.5 text-fg focus:outline-none focus:border-accent font-mono text-xs disabled:opacity-60"
            />
            <button
              class="flex items-center gap-1 px-3 py-1.5 rounded-md bg-elevated hover:bg-hover border border-edge text-fg transition-colors disabled:opacity-50"
              onclick={pickFile}
              disabled={isRestoring}
            >
              <FileText class="w-3.5 h-3.5" /><span>{t('common.browse')}</span>
            </button>
          </div>
          <p class="text-[11px] text-faint">
            {t('isql.note')}
          </p>
        </div>

        {#if isRestoring}
          <div class="space-y-1.5">
            <div class="h-1.5 rounded-full bg-elevated overflow-hidden">
              <div
                class="h-full bg-accent-strong transition-all duration-200"
                style={`width: ${(progress?.pct ?? 0).toFixed(1)}%`}
              ></div>
            </div>
            <div class="text-[11px] text-faint font-mono">
              {t('isql.progress', {
                count: progress?.statements ?? 0,
                pct: (progress?.pct ?? 0).toFixed(0),
              })}
            </div>
          </div>
        {/if}

        {#if report}
          <div
            class={`p-2.5 rounded-md border text-xs flex items-start gap-2 ${
              report.statements_failed > 0
                ? 'bg-warn-bg border-warn-edge text-warn'
                : 'bg-ok-bg border-ok-edge text-ok'
            }`}
          >
            {#if report.statements_failed > 0}
              <AlertTriangle class="w-4 h-4 shrink-0" />
            {:else}
              <CheckCircle2 class="w-4 h-4 shrink-0" />
            {/if}
            <div class="space-y-0.5">
              <div>
                {t('isql.done', {
                  ok: report.statements_ok,
                  total: report.statements_total,
                  secs: (report.elapsed_ms / 1000).toFixed(1),
                })}
              </div>
              {#if report.compressed}
                <div class="opacity-80">{t('isql.compressed')}</div>
              {/if}
              {#if report.statements_skipped > 0}
                <div class="opacity-80">{t('isql.skipped', { count: report.statements_skipped })}</div>
              {/if}
            </div>
          </div>

          {#if report.errors.length > 0}
            <div class="space-y-1">
              <div class="text-[11px] text-muted uppercase font-semibold">
                {t('isql.failed', { count: report.statements_failed })}
              </div>
              <div class="max-h-40 overflow-y-auto rounded-md border border-edge bg-elevated divide-y divide-edge">
                {#each report.errors as e}
                  <div class="px-2.5 py-1.5 select-text">
                    <div class="text-err text-xs font-mono">#{e.index} - {e.message}</div>
                    <div class="text-faint font-mono text-[11px] truncate" title={e.snippet}>{e.snippet}</div>
                  </div>
                {/each}
              </div>
            </div>
          {/if}
        {/if}
        {#if errorMsg}
          <div class="p-2.5 rounded-md border bg-err-bg border-err-edge text-err text-xs font-mono select-text">
            {errorMsg}
          </div>
        {/if}
      </div>

      <!-- Footer -->
      <div class="p-3 border-t border-edge bg-subtle flex justify-end gap-2">
        <button
          class="px-3 py-1.5 rounded-md hover:bg-hover text-muted hover:text-fg disabled:opacity-40"
          onclick={close}
          disabled={isRestoring}
        >
          {t('common.close')}
        </button>
        <button
          class="px-4 py-1.5 rounded-md bg-accent-strong hover:opacity-95 text-white font-semibold transition-colors disabled:opacity-50"
          onclick={runRestore}
          disabled={isRestoring || !filePath.trim()}
        >
          {isRestoring ? t('isql.restoring') : t('isql.restore')}
        </button>
      </div>
    </div>
  </div>
{/if}
