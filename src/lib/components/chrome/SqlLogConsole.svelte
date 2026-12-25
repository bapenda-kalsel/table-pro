<script lang="ts">
  import { onDestroy } from 'svelte';
  import { workspace } from '$lib/stores/workspace.svelte';
  import { api } from '$lib/api';
  import { t } from '$lib/i18n/i18n.svelte';
  import { loadPaneSize } from '$lib/utils/paneSize';
  import ResizeHandle from './ResizeHandle.svelte';
  import { Terminal, Trash2, X, Copy, Check, Clock } from 'lucide-svelte';

  const CONSOLE_PANE = { key: 'console', initial: 176, min: 96, max: 480 };
  let height = $state(loadPaneSize(CONSOLE_PANE));

  let copiedId = $state<string | null>(null);
  let copyTimer: ReturnType<typeof setTimeout> | null = null;

  onDestroy(() => {
    if (copyTimer !== null) clearTimeout(copyTimer);
  });

  function copyLog(id: string, text: string) {
    navigator.clipboard.writeText(text).catch(() => {});
    copiedId = id;
    if (copyTimer !== null) clearTimeout(copyTimer);
    copyTimer = setTimeout(() => {
      copiedId = null;
      copyTimer = null;
    }, 2000);
  }

  async function clearLogs() {
    await api.clearSqlLogs();
    await workspace.refreshAfterMutation({ logs: true });
  }
</script>

{#if workspace.isLogConsoleOpen}
  <ResizeHandle bind:size={height} config={CONSOLE_PANE} axis="y" invert label={t('console.resize')} />
  <div class="shrink-0 max-h-[40%] bg-subtle flex flex-col text-xs select-none" style={`height: ${height}px`}>
    <!-- Header -->
    <div class="h-8 shrink-0 border-b border-edge bg-panel flex items-center justify-between px-3 text-muted">
      <div class="flex items-center gap-2 font-medium">
        <Terminal class="w-3.5 h-3.5 text-accent" />
        <span class="text-fg">{t('console.title')}</span>
        <span class="text-[11px] text-faint font-mono">({t('console.events', { count: workspace.sqlLogs.length })})</span>
      </div>

      <div class="flex items-center gap-1.5">
        <button
          class="p-1.5 rounded hover:bg-hover text-muted hover:text-fg transition-colors"
          onclick={clearLogs}
          title={t('console.clear_hint')}
          aria-label={t('console.clear_hint')}
        >
          <Trash2 class="w-3.5 h-3.5" />
        </button>
        <button
          class="p-1.5 rounded hover:bg-hover text-muted hover:text-fg transition-colors"
          onclick={() => (workspace.isLogConsoleOpen = false)}
          title={t('console.close_hint')}
          aria-label={t('console.close_hint')}
        >
          <X class="w-3.5 h-3.5" />
        </button>
      </div>
    </div>

    <!-- Logs List -->
    <div class="flex-1 overflow-y-auto p-2 space-y-1 font-mono text-xs">
      {#if workspace.sqlLogs.length === 0}
        <div class="text-faint p-2">{t('console.empty')}</div>
      {:else}
        {#each workspace.sqlLogs.slice().reverse() as log (log.id)}
          <div
            class={`relative flex items-start justify-between p-1.5 rounded transition-colors group ${
              log.is_error
                ? 'bg-err-bg text-err border-l-2 border-err'
                : 'hover:bg-hover text-fg2'
            }`}
          >
            <div class="flex items-start gap-2.5 overflow-hidden">
              <span class="text-faint shrink-0 text-[11px]">{log.timestamp}</span>
              <div class="flex items-center gap-1 text-accent shrink-0 text-[11px]">
                <Clock class="w-2.5 h-2.5" />
                <span>{log.duration_ms.toFixed(1)}ms</span>
              </div>
              <span class="truncate select-text font-mono text-fg">{log.query}</span>
              {#if log.error_message}
                <span class="text-err text-[11px] font-sans truncate">({log.error_message})</span>
              {/if}
            </div>

            <button
              class="absolute right-0.5 top-0.5 opacity-0 group-hover:opacity-100 focus-visible:opacity-100 p-1.5 rounded bg-elevated text-muted hover:text-fg transition-opacity"
              onclick={() => copyLog(log.id, log.query)}
              title={t('console.copy_hint')}
              aria-label={t('console.copy_hint')}
            >
              {#if copiedId === log.id}
                <Check class="w-3 h-3 text-ok" />
              {:else}
                <Copy class="w-3 h-3" />
              {/if}
            </button>
          </div>
        {/each}
      {/if}
    </div>
  </div>
{/if}
