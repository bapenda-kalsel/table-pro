<script lang="ts">
  import { tick } from 'svelte';
  import { workspace } from '$lib/stores/workspace.svelte';
  import { confirmDialog } from '$lib/stores/confirm.svelte';
  import { matchesShortcut } from '$lib/utils/keyboard';
  import { Search, Table, Terminal } from 'lucide-svelte';
  import { t } from '$lib/i18n/i18n.svelte';
  import { focusOnMount } from '$lib/utils/actions';

  let filterQuery = $state('');

  $effect(() => {
    if (!workspace.isQuickSwitcherOpen) {
      filterQuery = '';
      activeIndex = 0;
    }
  });

  // Row 0 is "New Query" until the user types; then tables come first.
  let activeIndex = $state(0);
  let list = $state<HTMLDivElement>();

  let filteredItems = $derived(
    workspace.tables.filter((tbl) =>
      tbl.name.toLowerCase().includes(filterQuery.toLowerCase())
    )
  );

  let showNewQuery = $derived(!filterQuery.trim() || filteredItems.length === 0);
  let tableOffset = $derived(showNewQuery ? 1 : 0);
  let itemCount = $derived(filteredItems.length + tableOffset);

  function moveActive(step: number) {
    activeIndex = (activeIndex + step + itemCount) % itemCount;
    tick().then(() => list?.querySelector('[aria-selected="true"]')?.scrollIntoView({ block: 'nearest' }));
  }

  function openActive() {
    if (showNewQuery && activeIndex === 0) return openNewQuery();
    const tbl = filteredItems[activeIndex - tableOffset];
    if (tbl) openTable(tbl.name);
  }

  function onInputKeyDown(e: KeyboardEvent) {
    if (e.key === 'ArrowDown') moveActive(1);
    else if (e.key === 'ArrowUp') moveActive(-1);
    else if (e.key === 'Enter' && !e.isComposing) openActive();
    else return;
    e.preventDefault();
  }

  function openTable(tableName: string) {
    workspace.openTableTab(tableName);
    workspace.isQuickSwitcherOpen = false;
  }

  function openNewQuery() {
    workspace.openQueryTab();
    workspace.isQuickSwitcherOpen = false;
  }

  function handleKeyDown(e: KeyboardEvent) {
    if (confirmDialog.current || e.defaultPrevented) return;
    if (matchesShortcut(e, 'p', { mod: true })) {
      if (workspace.hasOpenModal && !workspace.isQuickSwitcherOpen) return;
      e.preventDefault();
      workspace.isQuickSwitcherOpen = !workspace.isQuickSwitcherOpen;
    } else if (workspace.isQuickSwitcherOpen && e.key === 'Escape') {
      e.preventDefault();
      e.stopImmediatePropagation();
      workspace.isQuickSwitcherOpen = false;
    }
  }
</script>

<svelte:window onkeydown={handleKeyDown} />

{#if workspace.isQuickSwitcherOpen}
  <!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_static_element_interactions -->
  <div
    class="fixed inset-0 bg-black/60 backdrop-blur-xs flex items-start justify-center pt-24 z-50 p-4"
    onclick={(e) => e.target === e.currentTarget && (workspace.isQuickSwitcherOpen = false)}
  >
    <div
      class="w-[500px] bg-panel border border-edge rounded-xl shadow-2xl flex flex-col text-xs overflow-hidden select-none"
      role="dialog"
      aria-modal="true"
      aria-label={t('qs.placeholder')}
    >
      <!-- Search Bar -->
      <div class="p-3 border-b border-edge flex items-center gap-2 bg-subtle">
        <Search class="w-4 h-4 text-accent" />
        <input
          type="text"
          placeholder={t('qs.placeholder')}
          aria-label={t('qs.placeholder')}
          role="combobox"
          aria-expanded="true"
          aria-controls="qs-list"
          aria-activedescendant={`qs-${activeIndex}`}
          bind:value={filterQuery}
          oninput={() => (activeIndex = 0)}
          onkeydown={onInputKeyDown}
          use:focusOnMount
          class="flex-1 bg-transparent text-fg placeholder-faint focus:outline-none text-sm h-7"
        />
        <kbd class="px-1.5 py-0.5 rounded bg-elevated border border-edge text-[11px] text-muted font-mono">ESC</kbd>
      </div>

      <!-- Quick Actions List -->
      <div bind:this={list} id="qs-list" role="listbox" class="max-h-[50vh] overflow-y-auto p-1.5 space-y-0.5">
        <!-- New Query Action -->
        {#if showNewQuery}
        <div
          id="qs-0"
          class={`flex items-center gap-2.5 px-3 py-2 rounded-lg text-fg cursor-pointer ${activeIndex === 0 ? 'bg-hover' : ''}`}
          onclick={openNewQuery}
          onkeydown={(e) => e.key === 'Enter' && openNewQuery()}
          onpointermove={() => (activeIndex = 0)}
          tabindex="-1"
          role="option"
          aria-selected={activeIndex === 0}
        >
          <div class="p-1.5 rounded-md bg-accent-soft border border-accent-edge text-accent">
            <Terminal class="w-3.5 h-3.5" />
          </div>
          <div>
            <div class="font-semibold text-fg">{t('qs.new_query')}</div>
            <div class="text-[11px] text-faint">{t('qs.new_query_desc')}</div>
          </div>
        </div>
        {/if}

        <div class="px-2 pt-2 pb-1 text-[11px] font-semibold text-faint uppercase tracking-wider">
          {t('qs.tables', { count: filteredItems.length })}
        </div>

        {#each filteredItems as tbl, i (tbl.name)}
          {@const idx = i + tableOffset}
          <div
            id={`qs-${idx}`}
            class={`flex items-center justify-between gap-3 px-3 py-2 rounded-lg cursor-pointer ${
              activeIndex === idx ? 'bg-hover text-fg' : 'text-fg2'
            }`}
            onclick={() => openTable(tbl.name)}
            onkeydown={(e) => e.key === 'Enter' && openTable(tbl.name)}
            onpointermove={() => (activeIndex = idx)}
            tabindex="-1"
            role="option"
            aria-selected={activeIndex === idx}
          >
            <div class="flex items-center gap-2 min-w-0">
              <Table class="w-3.5 h-3.5 shrink-0 text-accent" />
              <span class="font-medium truncate" title={tbl.name}>{tbl.name}</span>
            </div>
            {#if tbl.row_count_estimate !== undefined && tbl.row_count_estimate !== null}
              <span class="shrink-0 text-[11px] text-faint font-mono">{t('common.rows', { count: tbl.row_count_estimate.toLocaleString() })}</span>
            {/if}
          </div>
        {/each}
      </div>
    </div>
  </div>
{/if}
