<script lang="ts">
  import { onDestroy, untrack } from 'svelte';
  import { workspace } from '$lib/stores/workspace.svelte';
  import { api } from '$lib/api';
  import { apiErrorMessage } from '$lib/api/errors';
  import type { FullTableSchema } from '$lib/types';
  import { FileCode, Copy, Check, KeyRound, Link, Zap, Table2 } from 'lucide-svelte';
  import { t } from '$lib/i18n/i18n.svelte';

  type SectionKey = 'columns' | 'indexes' | 'fks' | 'triggers' | 'ddl';

  let { tableName }: { tableName: string } = $props();

  let schema = $state<FullTableSchema | null>(null);
  let copied = $state(false);
  let loadError = $state<string | null>(null);
  let activeSection = $state<SectionKey>('columns');
  let loadSeq = 0;
  let copyTimer: ReturnType<typeof setTimeout> | null = null;

  onDestroy(() => {
    loadSeq++;
    if (copyTimer !== null) clearTimeout(copyTimer);
  });

  let sections = $derived<{ key: SectionKey; label: string; icon: any }[]>([
    { key: 'columns', label: `${t('structure.sec_columns')} (${schema?.columns.length ?? 0})`, icon: Table2 },
    { key: 'indexes', label: `${t('structure.sec_indexes')} (${schema?.indexes.length ?? 0})`, icon: KeyRound },
    { key: 'fks', label: `${t('structure.sec_fks')} (${schema?.foreign_keys.length ?? 0})`, icon: Link },
    { key: 'triggers', label: `${t('structure.sec_triggers')} (${schema?.triggers.length ?? 0})`, icon: Zap },
    { key: 'ddl', label: 'DDL', icon: FileCode },
  ]);

  $effect(() => {
    const tbl = tableName;
    const connId = workspace.activeConnection?.id;
    if (tbl && connId) {
      untrack(() => loadStructure(connId, tbl));
    }
  });

  async function loadStructure(connId: string, tbl: string) {
    const seq = ++loadSeq;
    const epoch = workspace.sessionEpoch;
    schema = null;
    loadError = null;
    try {
      const res = await api.getFullSchema(connId, tbl);
      if (seq !== loadSeq || epoch !== workspace.sessionEpoch) return;
      schema = res;
    } catch (err: unknown) {
      if (seq === loadSeq && epoch === workspace.sessionEpoch) {
        loadError = apiErrorMessage(err);
      }
    }
  }

  function copyDdl() {
    if (!schema?.ddl) return;
    navigator.clipboard.writeText(schema.ddl).catch(() => {});
    copied = true;
    if (copyTimer !== null) clearTimeout(copyTimer);
    copyTimer = setTimeout(() => {
      copied = false;
      copyTimer = null;
    }, 2000);
  }

</script>

<div class="flex-1 flex flex-col h-full bg-app text-xs select-none overflow-hidden">
  <!-- Header -->
  <div class="h-10 border-b border-edge bg-panel flex items-center justify-between px-4">
    <div class="flex items-center gap-2 font-semibold text-fg">
      <FileCode class="w-4 h-4 text-accent" />
      <span>{t('structure.title', { table: tableName })}</span>
    </div>
    <button
      class="flex items-center gap-1.5 px-2.5 py-1 rounded-md bg-elevated hover:bg-hover border border-edge text-fg transition-colors"
      onclick={copyDdl}
    >
      {#if copied}
        <Check class="w-3.5 h-3.5 text-ok" />
        <span class="text-ok">{t('structure.copied')}</span>
      {:else}
        <Copy class="w-3.5 h-3.5" />
        <span>{t('structure.copy')}</span>
      {/if}
    </button>
  </div>

  <!-- Section tabs -->
  <div class="h-9 border-b border-edge bg-subtle flex items-center px-2 gap-1">
    {#each sections as s}
      {@const Icon = s.icon}
      <button
        class={`flex items-center gap-1.5 px-3 py-1.5 rounded-md text-[11px] font-medium transition-colors ${
          activeSection === s.key
            ? 'bg-elevated text-fg border border-strong'
            : 'text-muted hover:text-fg hover:bg-elevated'
        }`}
        onclick={() => (activeSection = s.key)}
      >
        <Icon class={`w-3.5 h-3.5 ${activeSection === s.key ? 'text-accent' : 'text-muted'}`} />
        <span>{s.label}</span>
      </button>
    {/each}
  </div>

  <div class="flex-1 overflow-auto p-4">
    {#if loadError}
      <div class="p-4 bg-err-bg border-l-2 border-err text-err font-mono text-xs">{loadError}</div>
    {:else if !schema}
      <!-- Layout-matched skeletal loader -->
      <div class="border border-edge rounded-lg overflow-hidden bg-panel animate-pulse" role="status" aria-label={t('structure.loading')}>
        <div class="flex bg-elevated border-b border-edge px-3 py-2.5 gap-4">
          {#each Array(5) as _}
            <div class="flex-1 h-2.5 rounded bg-subtle"></div>
          {/each}
        </div>
        {#each Array(8) as _, r}
          <div class="flex border-b border-edge/50 px-3 py-2.5 gap-4">
            {#each Array(5) as _, c}
              <div class="flex-1">
                <div class="h-2.5 rounded bg-elevated" style={`width: ${40 + ((r * 11 + c * 17) % 45)}%`}></div>
              </div>
            {/each}
          </div>
        {/each}
      </div>
    {:else}

      {#if activeSection === 'columns'}
        <div class="border border-edge rounded-lg overflow-hidden bg-panel">
          <table class="w-full text-left font-mono text-[11px]">
            <thead class="bg-elevated text-muted border-b border-edge">
              <tr>
                <th class="px-3 py-2">{t('structure.col_name')}</th>
                <th class="px-3 py-2">{t('structure.col_type')}</th>
                <th class="px-3 py-2">{t('structure.col_nullable')}</th>
                <th class="px-3 py-2">{t('structure.col_pk')}</th>
                <th class="px-3 py-2">{t('structure.col_default')}</th>
              </tr>
            </thead>
            <tbody>
              {#each schema.columns as col}
                <tr class="border-b border-edge/50 hover:bg-hover">
                  <td class="px-3 py-2 font-semibold text-fg">
                    <span class="flex items-center gap-1.5">
                      {#if col.is_primary_key}
                        <span title={t('structure.col_pk')} class="inline-flex">
                          <KeyRound class="w-3 h-3 text-warn shrink-0" />
                        </span>
                      {/if}
                      <span>{col.name}</span>
                    </span>
                  </td>
                  <td class="px-3 py-2 text-accent">{col.data_type || t('structure.no_type')}</td>
                  <td class="px-3 py-2 text-muted">{col.is_nullable ? 'YES' : 'NO'}</td>
                  <td class="px-3 py-2">
                    <span class={col.is_primary_key ? 'text-warn font-bold' : 'text-faint'}>
                      {col.is_primary_key ? 'PRIMARY KEY' : '-'}
                    </span>
                  </td>
                  <td class="px-3 py-2 text-muted">{col.default_value || '-'}</td>
                </tr>
              {/each}
            </tbody>
          </table>
        </div>

      {:else if activeSection === 'indexes'}
        {#if schema.indexes.length === 0}
          <div class="p-10 rounded-lg border border-edge bg-panel flex flex-col items-center justify-center text-center gap-2 text-faint">
            <KeyRound class="w-5 h-5 text-muted" />
            <div class="text-xs text-muted">{t('structure.no_indexes')}</div>
          </div>
        {:else}
          <div class="border border-edge rounded-lg overflow-hidden bg-panel">
            <table class="w-full text-left font-mono text-[11px]">
              <thead class="bg-elevated text-muted border-b border-edge">
                <tr>
                  <th class="px-3 py-2">{t('structure.idx_name')}</th>
                  <th class="px-3 py-2">{t('structure.idx_columns')}</th>
                  <th class="px-3 py-2">{t('structure.idx_unique')}</th>
                  <th class="px-3 py-2">{t('structure.idx_origin')}</th>
                  <th class="px-3 py-2">{t('structure.idx_partial')}</th>
                </tr>
              </thead>
              <tbody>
                {#each schema.indexes as idx}
                  <tr class="border-b border-edge/50 hover:bg-hover">
                    <td class="px-3 py-2 font-semibold text-fg">{idx.name}</td>
                    <td class="px-3 py-2 text-accent">{idx.columns.join(', ') || '-'}</td>
                    <td class="px-3 py-2">
                      <span class={idx.is_unique ? 'text-ok font-bold' : 'text-faint'}>
                        {idx.is_unique ? 'UNIQUE' : '-'}
                      </span>
                    </td>
                    <td class="px-3 py-2 text-muted">
                      {idx.origin === 'pk' ? t('structure.origin_pk') : idx.origin === 'u' ? t('structure.origin_uq') : t('structure.origin_idx')}
                    </td>
                    <td class="px-3 py-2 text-muted">{idx.is_partial ? 'PARTIAL' : '-'}</td>
                  </tr>
                {/each}
              </tbody>
            </table>
          </div>
        {/if}

      {:else if activeSection === 'fks'}
        {#if schema.foreign_keys.length === 0}
          <div class="p-10 rounded-lg border border-edge bg-panel flex flex-col items-center justify-center text-center gap-2 text-faint">
            <Link class="w-5 h-5 text-muted" />
            <div class="text-xs text-muted">{t('structure.no_fks')}</div>
          </div>
        {:else}
          <div class="border border-edge rounded-lg overflow-hidden bg-panel">
            <table class="w-full text-left font-mono text-[11px]">
              <thead class="bg-elevated text-muted border-b border-edge">
                <tr>
                  <th class="px-3 py-2">{t('structure.fk_column')}</th>
                  <th class="px-3 py-2">{t('structure.fk_references')}</th>
                  <th class="px-3 py-2">ON UPDATE</th>
                  <th class="px-3 py-2">ON DELETE</th>
                </tr>
              </thead>
              <tbody>
                {#each schema.foreign_keys as fk}
                  <tr class="border-b border-edge/50 hover:bg-hover">
                    <td class="px-3 py-2 text-fg font-semibold">{fk.from_column}</td>
                    <td class="px-3 py-2 text-accent">
                      <button class="hover:underline" onclick={() => workspace.openTableTab(fk.referenced_table)}>
                        {fk.referenced_table}
                      </button>.{fk.to_column ?? '?'}
                    </td>
                    <td class="px-3 py-2 text-muted">{fk.on_update}</td>
                    <td class="px-3 py-2 text-muted">{fk.on_delete}</td>
                  </tr>
                {/each}
              </tbody>
            </table>
          </div>
        {/if}

      {:else if activeSection === 'triggers'}
        {#if schema.triggers.length === 0}
          <div class="p-10 rounded-lg border border-edge bg-panel flex flex-col items-center justify-center text-center gap-2 text-faint">
            <Zap class="w-5 h-5 text-muted" />
            <div class="text-xs text-muted">{t('structure.no_triggers')}</div>
          </div>
        {:else}
          <div class="space-y-3">
            {#each schema.triggers as trig}
              <div class="border border-edge rounded-lg overflow-hidden bg-panel">
                <div class="p-2.5 border-b border-edge flex items-center gap-2">
                  <Zap class="w-3.5 h-3.5 text-accent" />
                  <span class="font-semibold text-fg">{trig.name}</span>
                </div>
                <pre class="p-3 font-mono text-[11px] text-fg2 overflow-x-auto select-text">{trig.sql}</pre>
              </div>
            {/each}
          </div>
        {/if}

      {:else if activeSection === 'ddl'}
        <div class="border border-edge rounded-lg overflow-hidden bg-panel">
          <div class="p-3 border-b border-edge font-semibold text-fg2">
            {t('structure.ddl_title')}
          </div>
          <pre class="p-4 font-mono text-[11px] text-fg2 bg-app overflow-x-auto select-text">{schema.ddl ?? t('structure.no_ddl')}</pre>
        </div>
      {/if}
    {/if}
  </div>
</div>
