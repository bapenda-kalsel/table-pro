<script lang="ts">
  import { workspace } from '$lib/stores/workspace.svelte';
  import { confirmDialog } from '$lib/stores/confirm.svelte';
  import { api } from '$lib/api';
  import type { DatabaseDriverType, ExplainResult, ExplainStep, QueryResultData, WorkspaceTab } from '$lib/types';
  import {
    Play,
    Download,
    Clock,
    CheckCircle2,
    Network,
    AlertTriangle,
    ShieldAlert,
    BookMarked,
    Trash2,
    ChevronLeft,
    ChevronRight,
    ChevronsLeft,
    ChevronsRight,
    Sparkles,
    Settings,
    X,
  } from 'lucide-svelte';
  import { containsDdlStatement, isWriteStatement, rowsToCsv } from '$lib/utils/sql';
  import { formatCellForDisplay } from '$lib/utils/cellValue';
  import { isApprovalCancelled, withProdGuard } from '$lib/api/approval';
  import { apiErrorMessage } from '$lib/api/errors';
  import { t } from '$lib/i18n/i18n.svelte';
  import { onMount } from 'svelte';
  import { EditorView, basicSetup } from 'codemirror';
  import { Compartment, Prec } from '@codemirror/state';
  import { sql, SQLite, MySQL, PostgreSQL } from '@codemirror/lang-sql';
  import { oneDark } from '@codemirror/theme-one-dark';
  import { theme } from '$lib/stores/theme.svelte';
  import { keymap, placeholder } from '@codemirror/view';
  import { shortcutLabel } from '$lib/utils/keyboard';
  import { isNumericType } from '$lib/utils/format';
  import { loadPaneSize } from '$lib/utils/paneSize';
  import ResizeHandle from '$lib/components/chrome/ResizeHandle.svelte';

  let { tab }: { tab: WorkspaceTab } = $props();

  const EDITOR_PANE = { key: 'editor', initial: 192, min: 96, max: 800 };
  let editorHeight = $state(loadPaneSize(EDITOR_PANE));
  let editorContainer: HTMLDivElement;
  let editorView: EditorView | null = null;
  const themeCompartment = new Compartment();
  const sqlCompartment = new Compartment();

  let destroyed = false;
  let execSeq = 0;
  let aiSeq = 0;

  let isExecuting = $state(false);
  let isExplaining = $state(false);
  let result = $state<QueryResultData | null>(null);
  let plan = $state<ExplainResult | null>(null);
  let errorMsg = $state<string | null>(null);

  // AI assistant
  let aiPrompt = $state('');
  let aiBusy = $state(false);
  let aiResult = $state<string | null>(null);
  let aiError = $state<string | null>(null);

  function cmDialect(driver?: DatabaseDriverType) {
    if (driver === 'mysql') return MySQL;
    if (driver === 'postgres') return PostgreSQL;
    return SQLite;
  }

  /** SQL completion schema: { tableName: [col1, col2, ...] } */
  function completionSchema(): Record<string, string[]> {
    const out: Record<string, string[]> = {};
    for (const [tbl, cols] of Object.entries(workspace.schemaCache)) {
      out[tbl] = cols.map((c) => c.name);
    }
    return out;
  }

  async function generateWithAi() {
    const connId = workspace.activeConnection?.id;
    const prompt = aiPrompt.trim();
    if (!connId || !prompt || aiBusy) return;
    const seq = ++aiSeq;
    const epoch = workspace.sessionEpoch;
    aiBusy = true;
    aiError = null;
    try {
      const res = await api.aiGenerate(connId, prompt, getExecutableText());
      if (destroyed || seq !== aiSeq || epoch !== workspace.sessionEpoch) return;
      aiResult = res.sql;
    } catch (err: unknown) {
      if (destroyed || seq !== aiSeq || epoch !== workspace.sessionEpoch) return;
      aiError = apiErrorMessage(err);
      aiResult = null;
    } finally {
      if (!destroyed && seq === aiSeq) {
        aiBusy = false;
      }
    }
  }

  /** Insert generated SQL at the cursor, or replace the whole document. */
  function applyAiSql(mode: 'insert' | 'replace') {
    if (!editorView || !aiResult) return;
    if (mode === 'replace') {
      editorView.dispatch({ changes: { from: 0, to: editorView.state.doc.length, insert: aiResult } });
    } else {
      const sel = editorView.state.selection.main;
      editorView.dispatch({ changes: { from: sel.from, to: sel.to, insert: aiResult } });
    }
    aiResult = null;
    aiPrompt = '';
    editorView.focus();
  }

  // Result pagination (client-side: executeQuery returns the full result set at once)
  let pageSize = $state(100);
  let page = $state(1);
  let totalPages = $derived(result ? Math.max(1, Math.ceil(result.rows.length / pageSize)) : 1);
  let currentPage = $derived(Math.min(page, totalPages));
  let pagedRows = $derived(
    result ? result.rows.slice((currentPage - 1) * pageSize, currentPage * pageSize) : []
  );

  // Writes come back as one "Affected Rows" cell; a SELECT is counted by its rows.
  let resultSummary = $derived.by(() => {
    if (!result) return '';
    return result.columns[0] === 'Affected Rows'
      ? t('editor.affected', { count: result.affected_rows.toLocaleString() })
      : t('common.rows', { count: result.rows.length.toLocaleString() });
  });

  function goToPage(p: number) {
    page = Math.min(Math.max(p, 1), totalPages);
  }

  function setPageSize(n: number) {
    pageSize = n;
    page = 1;
  }

  // Snippets (Workbench-style saved queries)
  let isSnippetOpen = $state(false);
  let snippetName = $state('');

  function insertSnippet(snippetSql: string) {
    if (!editorView) return;
    const sel = editorView.state.selection.main;
    editorView.dispatch({
      changes: { from: sel.from, to: sel.to, insert: snippetSql },
      selection: { anchor: sel.from + snippetSql.length },
      scrollIntoView: true,
    });
    editorView.focus();
    isSnippetOpen = false;
  }

  async function saveCurrentAsSnippet() {
    if (!editorView || !snippetName.trim()) return;
    await workspace.saveSnippet(snippetName.trim(), editorView.state.doc.toString());
    snippetName = '';
  }

  onMount(() => {
    // Highest precedence so Mod-Enter executes the query instead of basicSetup's insertBlankLine.
    const runKeymap = Prec.highest(
      keymap.of([
        {
          key: 'Mod-Enter',
          run: () => {
            runCurrentQuery();
            return true;
          },
        },
      ]),
    );

    editorView = new EditorView({
      doc: tab.queryText ?? '',
      extensions: [
        runKeymap,
        basicSetup,
        placeholder(t('editor.placeholder')),
        EditorView.theme({
          '&': { height: '100%', fontSize: '13px', backgroundColor: 'var(--bg-input)' },
          '.cm-gutters': { backgroundColor: 'var(--bg-subtle)', color: 'var(--text-faint)', borderRight: '1px solid var(--border-edge)' },
          '.cm-scroller': { fontFamily: 'var(--font-mono)' },
          '&.cm-focused': { outline: 'none' },
        }),
        sqlCompartment.of(
          sql({
            dialect: cmDialect(workspace.activeConnection?.driver),
            schema: completionSchema(),
            upperCaseKeywords: true,
          }),
        ),
        themeCompartment.of(theme.current === 'dark' ? oneDark : []),
        // Keep the draft in tab state so workspace-level unsaved-work
        // checks (switch/disconnect/close) see edits made here.
        EditorView.updateListener.of((u) => {
          if (u.docChanged) {
            workspace.updateTabDraft(tab.id, u.state.doc.toString());
          }
        }),
      ],
      parent: editorContainer,
    });

    return () => {
      destroyed = true;
      execSeq++;
      aiSeq++;
      editorView?.destroy();
      editorView = null;
    };
  });

  // Live-update CodeMirror theme when user toggles dark/light mode.
  $effect(() => {
    const isDark = theme.current === 'dark';
    editorView?.dispatch({
      effects: themeCompartment.reconfigure(isDark ? oneDark : []),
    });
  });

  // Live-update SQL dialect & autocomplete schema when schemaCache or driver changes.
  $effect(() => {
    const driver = workspace.activeConnection?.driver;
    const schema = completionSchema();
    editorView?.dispatch({
      effects: sqlCompartment.reconfigure(
        sql({
          dialect: cmDialect(driver),
          schema,
          upperCaseKeywords: true,
        }),
      ),
    });
  });

  /** Text to execute: current selection if any, otherwise the whole doc. */
  function getExecutableText(): string {
    if (!editorView) return '';
    const sel = editorView.state.selection.main;
    if (!sel.empty) return editorView.state.sliceDoc(sel.from, sel.to);
    return editorView.state.doc.toString();
  }

  async function runCurrentQuery() {
    const conn = workspace.activeConnection;
    if (!editorView || !conn || isExecuting) return;
    const text = getExecutableText();
    if (!text.trim()) return;

    const connId = conn.id;
    const dialect = conn.driver;
    const seq = ++execSeq;
    const epoch = workspace.sessionEpoch;

    // Production writes are confirmed through the backend challenge — the
    // server analyzes the whole batch and issues a one-shot approval token
    // bound to this exact statement.
    let succeeded = false;
    isExecuting = true;
    errorMsg = null;
    plan = null;
    try {
      const res = await withProdGuard((tok) => api.executeQuery(connId, text, tok));
      succeeded = true;
      if (destroyed || seq !== execSeq || epoch !== workspace.sessionEpoch) return;
      result = res;
      page = 1;
      if (isWriteStatement(text, dialect)) {
        workspace.bumpTableDataVersion();
      }
    } catch (err: unknown) {
      if (isApprovalCancelled(err)) return;
      if (destroyed || seq !== execSeq || epoch !== workspace.sessionEpoch) return;
      errorMsg = apiErrorMessage(err);
      await workspace.refreshLogs().catch(() => {});
    } finally {
      if (!destroyed && seq === execSeq) {
        isExecuting = false;
      }
    }

    if (succeeded && epoch === workspace.sessionEpoch) {
      await workspace.refreshAfterMutation({
        logs: true,
        tables: true,
        schema: containsDdlStatement(text, dialect),
      });
    }
  }

  async function explainCurrentQuery() {
    const connId = workspace.activeConnection?.id;
    if (!editorView || !connId || isExplaining) return;
    const text = getExecutableText();
    if (!text.trim()) return;

    const seq = ++execSeq;
    const epoch = workspace.sessionEpoch;
    let succeeded = false;
    isExplaining = true;
    errorMsg = null;
    try {
      const res = await api.explainQuery(connId, text);
      succeeded = true;
      if (destroyed || seq !== execSeq || epoch !== workspace.sessionEpoch) return;
      plan = res;
      result = null;
    } catch (err: unknown) {
      if (destroyed || seq !== execSeq || epoch !== workspace.sessionEpoch) return;
      errorMsg = apiErrorMessage(err);
      plan = null;
    } finally {
      if (!destroyed && seq === execSeq) {
        isExplaining = false;
      }
    }

    if (succeeded && epoch === workspace.sessionEpoch) {
      await workspace.refreshAfterMutation({ logs: true });
    }
  }

  function exportCsv() {
    if (!result) return;
    const csv = rowsToCsv(result.columns, result.rows);
    const blob = new Blob([csv], { type: 'text/csv;charset=utf-8;' });
    const url = URL.createObjectURL(blob);
    const link = document.createElement('a');
    link.setAttribute('href', url);
    link.setAttribute('download', 'query_result.csv');
    document.body.appendChild(link);
    link.click();
    document.body.removeChild(link);
    setTimeout(() => URL.revokeObjectURL(url), 1000);
  }

  const planSeverity = $derived(plan ? (plan.has_full_scan ? 'warn' : 'ok') : 'ok');

  function handleKeyDown(e: KeyboardEvent) {
    if (isSnippetOpen && !confirmDialog.current && !workspace.hasOpenModal && !e.defaultPrevented && e.key === 'Escape') {
      e.preventDefault();
      e.stopImmediatePropagation();
      isSnippetOpen = false;
    }
  }
</script>

<svelte:window onkeydown={handleKeyDown} onclick={() => (isSnippetOpen = false)} />

{#snippet planNode(step: ExplainStep, depth: number)}
  <div class="flex items-start gap-2 py-0.5" style={`padding-left: ${depth * 16}px`}>
    <span class="text-faint shrink-0 select-none">{depth > 0 ? '↳' : '●'}</span>
    <span
      class={`font-mono ${
        step.detail.toUpperCase().includes('SCAN') && !step.detail.toUpperCase().includes('USING INDEX')
          ? 'text-warn'
          : step.detail.toUpperCase().includes('USING INDEX')
            ? 'text-ok'
            : 'text-fg2'
      }`}
    >
      {step.detail}
    </span>
  </div>
  {#each step.children as child}
    {@render planNode(child, depth + 1)}
  {/each}
{/snippet}

<div class="flex-1 flex flex-col h-full bg-app text-xs select-none overflow-hidden">
  <!-- Query Action Toolbar -->
  <div class="h-10 shrink-0 border-b border-edge bg-panel flex items-center justify-between gap-2 px-3">
    <div class="flex items-center gap-2">
      <button
        class="flex items-center gap-1.5 px-3 py-1 rounded-md bg-accent-strong hover:opacity-95 text-white font-semibold transition-all disabled:opacity-50"
        onclick={runCurrentQuery}
        disabled={isExecuting || !workspace.activeConnection}
        title={t('editor.run_hint')}
      >
        <Play class="w-3.5 h-3.5 fill-current" />
        <span>{isExecuting ? t('editor.running') : t('editor.run')}</span>
        <kbd class="ml-1 text-[11px] opacity-85 font-mono">{shortcutLabel('⌘⏎')}</kbd>
      </button>

      <button
        class="flex items-center gap-1.5 px-2.5 py-1 rounded-md bg-elevated hover:bg-hover text-fg transition-colors border border-edge disabled:opacity-50"
        onclick={explainCurrentQuery}
        disabled={isExplaining || !workspace.activeConnection}
        title={t('editor.explain_hint')}
      >
        <Network class="w-3.5 h-3.5 text-muted" />
        <span>{isExplaining ? t('editor.explaining') : t('editor.explain')}</span>
      </button>

      <!-- Snippets dropdown -->
      <div class="relative">
        <button
          class="flex items-center gap-1.5 px-2.5 py-1 rounded-md bg-elevated hover:bg-hover text-fg transition-colors border border-edge"
          onclick={(e) => {
            e.stopPropagation();
            isSnippetOpen = !isSnippetOpen;
          }}
          title={t('editor.snippets_hint')}
        >
          <BookMarked class="w-3.5 h-3.5 text-muted" />
          <span>{t('editor.snippets')}</span>
        </button>
        {#if isSnippetOpen}
          <div
            class="absolute left-0 top-8 w-80 rounded-lg border border-edge bg-elevated shadow-2xl z-40 overflow-hidden"
            role="menu"
            tabindex="-1"
            onclick={(e) => e.stopPropagation()}
            onkeydown={(e) => e.key === 'Escape' && (isSnippetOpen = false)}
          >
            <div class="max-h-56 overflow-y-auto p-1.5 space-y-0.5">
              {#if workspace.snippets.length === 0}
                <div class="p-3 text-faint text-xs">{t('editor.no_snippets')}</div>
              {:else}
                {#each workspace.snippets as snip}
                  <div class="group flex items-center gap-2 px-2.5 py-1.5 rounded hover:bg-hover cursor-pointer"
                    onclick={() => insertSnippet(snip.sql)}
                    onkeydown={(e) => e.target === e.currentTarget && e.key === 'Enter' && insertSnippet(snip.sql)}
                    tabindex="0"
                    role="button"
                    title={t('editor.snippet_insert_hint')}
                  >
                    <div class="flex-1 min-w-0">
                      <div class="text-fg font-medium truncate">{snip.name}</div>
                      <div class="text-[11px] text-faint font-mono truncate">{snip.sql}</div>
                    </div>
                    <button
                      class="opacity-0 group-hover:opacity-100 focus-visible:opacity-100 p-1.5 rounded hover:bg-err-bg text-faint hover:text-err shrink-0"
                      onclick={(e) => { e.stopPropagation(); workspace.deleteSnippet(snip.id); }}
                      title={t('editor.snippet_delete_hint')}
                      aria-label={t('editor.snippet_delete_hint')}
                    >
                      <Trash2 class="w-3 h-3" />
                    </button>
                  </div>
                {/each}
              {/if}
            </div>
            <!-- Save current editor content -->
            <div class="border-t border-edge p-2 flex gap-1.5 bg-panel">
              <input
                type="text"
                bind:value={snippetName}
                aria-label={t('editor.snippet_save_ph')}
                placeholder={t('editor.snippet_save_ph')}
                onkeydown={(e) => e.key === 'Enter' && saveCurrentAsSnippet()}
                class="flex-1 bg-input border border-edge rounded px-2 py-1 text-fg placeholder-faint focus:outline-none focus:border-accent text-xs"
              />
              <button
                class="px-2.5 py-1 rounded bg-accent-strong hover:opacity-95 text-white font-medium disabled:opacity-40"
                onclick={saveCurrentAsSnippet}
                disabled={!snippetName.trim()}
              >
                {t('common.save')}
              </button>
            </div>
          </div>
        {/if}
      </div>

      {#if workspace.activeConnection?.environment === 'production'}
        <span class="flex items-center gap-1 px-2 py-0.5 rounded bg-err-bg border border-err-edge text-err text-[11px] font-mono font-bold uppercase whitespace-nowrap">
          <ShieldAlert class="w-3 h-3" /> {t('editor.prod_guard')}
        </span>
      {/if}
    </div>

    <!-- Export Button -->
    {#if result && result.rows.length > 0}
      <button
        class="flex items-center gap-1 px-2.5 py-1 rounded-md bg-elevated hover:bg-hover border border-edge text-fg transition-colors"
        onclick={exportCsv}
        title={t('editor.export_hint')}
      >
        <Download class="w-3.5 h-3.5 text-muted" />
        <span>{t('editor.export')}</span>
      </button>
    {/if}
  </div>

  <!-- AI Assistant bar -->
  <div class="shrink-0 border-b border-edge bg-panel px-3 py-1 flex items-center gap-2">
    <Sparkles class="w-3.5 h-3.5 text-accent shrink-0" />
    <input
      type="text"
      bind:value={aiPrompt}
      aria-label={t('ai.prompt_placeholder')}
      placeholder={t('ai.prompt_placeholder')}
      onkeydown={(e) => e.key === 'Enter' && generateWithAi()}
      class="flex-1 min-w-0 h-7 bg-transparent text-fg placeholder-faint focus:outline-none text-xs font-mono"
    />
    <button
      class="px-2.5 py-1 rounded bg-accent-soft hover:opacity-90 border border-accent-edge text-accent text-xs font-medium transition-colors disabled:opacity-40"
      onclick={generateWithAi}
      disabled={aiBusy || !aiPrompt.trim() || !workspace.activeConnection}
    >
      {aiBusy ? t('ai.generating') : t('ai.generate')}
    </button>
    <button
      class="p-1.5 rounded hover:bg-hover text-faint hover:text-fg transition-colors"
      onclick={() => (workspace.isAiSettingsOpen = true)}
      title={t('ai.settings_hint')}
      aria-label={t('ai.settings_hint')}
    >
      <Settings class="w-3.5 h-3.5" />
    </button>
  </div>

  {#if aiError || aiResult}
    <div class="border-b border-edge bg-subtle px-3 py-2 space-y-1.5">
      {#if aiError}
        <div class="text-err text-xs">{aiError}</div>
      {/if}
      {#if aiResult}
        <pre class="font-mono text-xs text-fg whitespace-pre-wrap select-text">{aiResult}</pre>
        <div class="flex items-center gap-2">
          <button
            class="px-2.5 py-1 rounded bg-accent-strong hover:opacity-95 text-white text-xs font-medium"
            onclick={() => applyAiSql('insert')}
          >{t('ai.insert')}</button>
          <button
            class="px-2.5 py-1 rounded bg-elevated hover:bg-hover text-fg text-xs border border-edge"
            onclick={() => applyAiSql('replace')}
          >{t('ai.replace')}</button>
          <span class="flex-1"></span>
          <span class="text-[11px] text-faint">{t('ai.run_hint')}</span>
          <button
            class="p-0.5 text-faint hover:text-fg"
            onclick={() => (aiResult = null)}
            title={t('ai.dismiss')}
            aria-label={t('ai.dismiss')}
          >
            <X class="w-3 h-3" />
          </button>
        </div>
      {/if}
    </div>
  {/if}

  <!-- CodeMirror -->
  <div
    class="min-h-16 max-h-[60%] bg-input overflow-hidden"
    style={`height: ${editorHeight}px`}
    bind:this={editorContainer}
  ></div>
  <ResizeHandle bind:size={editorHeight} config={EDITOR_PANE} axis="y" label={t('editor.resize')} />

  <!-- Result area -->
  <div class="flex-1 min-h-32 overflow-auto bg-app relative">
    {#if isExecuting && result}
      <!-- Re-run progress bar: keeps the previous result visible while executing -->
      <div class="absolute top-0 left-0 right-0 h-0.5 z-20 overflow-hidden">
        <div class="h-full w-1/3 bg-accent" style="animation: query-slide 1s ease-in-out infinite"></div>
      </div>
    {/if}
    {#if errorMsg}
      <div class="p-4 bg-err-bg border-l-2 border-err text-err font-mono text-xs select-text">
        <div class="font-bold mb-1">{t('editor.exec_error')}</div>
        <div>{errorMsg}</div>
      </div>
    {:else if plan}
      <!-- Explain Plan / Query Audit view -->
      <div class="p-4 space-y-3">
        <div class="flex items-center gap-2 font-semibold text-fg">
          <Network class="w-4 h-4 text-accent" />
          <span>{t('editor.plan_title')}</span>
          {#if planSeverity === 'warn'}
            <span class="text-[11px] px-1.5 py-0.5 rounded bg-warn-bg border border-warn-edge text-warn font-mono font-bold uppercase">{t('editor.plan_warn')}</span>
          {:else}
            <span class="text-[11px] px-1.5 py-0.5 rounded bg-ok-bg border border-ok-edge text-ok font-mono font-bold uppercase">{t('editor.plan_ok')}</span>
          {/if}
        </div>

        <!-- Audit warnings -->
        <div class="space-y-1.5">
          {#each plan.warnings as w}
            <div
              class={`flex items-start gap-2 p-2.5 rounded-md border text-xs ${
                plan.has_full_scan
                  ? 'bg-warn-bg border-warn-edge text-warn'
                  : 'bg-ok-bg border-ok-edge text-ok'
              }`}
            >
              <AlertTriangle class={`w-3.5 h-3.5 mt-0.5 shrink-0 ${plan.has_full_scan ? 'text-warn' : 'text-ok'}`} />
              <span class="select-text">{w}</span>
            </div>
          {/each}
        </div>

        <!-- Plan tree -->
        <div class="rounded-lg border border-edge bg-subtle p-3 font-mono text-xs">
          {#if plan.steps.length === 0}
            <div class="text-faint">{t('editor.no_plan')}</div>
          {:else}
            {#each plan.steps as step}
              {@render planNode(step, 0)}
            {/each}
          {/if}
        </div>

        <div class="flex items-center gap-3 text-[11px] text-faint font-mono">
          <span>full_scan: {plan.has_full_scan ? t('common.yes') : t('common.no')}</span>
          <span>uses_index: {plan.uses_index ? t('common.yes') : t('common.no')}</span>
          <span>temp_btree: {plan.uses_temp_btree ? t('common.yes') : t('common.no')}</span>
        </div>
      </div>
    {:else if isExecuting}
      <!-- First-run loading skeleton: shimmer rows shaped like the result grid -->
      <div class="w-full font-mono text-xs animate-pulse" role="status" aria-label={t('editor.running')}>
        <div class="flex border-b border-edge bg-panel">
          <div class="w-10 px-2 py-2"></div>
          {#each Array(6) as _}
            <div class="flex-1 px-3 py-2"><div class="h-2.5 w-2/3 rounded bg-elevated"></div></div>
          {/each}
        </div>
        {#each Array(14) as _, r}
          <div class="flex border-b border-edge">
            <div class="w-10 px-2 py-2"></div>
            {#each Array(6) as _, c}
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
    {:else if !result}
      <div class="p-10 flex flex-col items-center justify-center text-center gap-2.5 text-faint">
        <div class="w-9 h-9 rounded-lg bg-elevated border border-edge flex items-center justify-center text-muted">
          <Play class="w-4 h-4" />
        </div>
        <div class="font-medium text-fg2 text-xs">{t('editor.hint_run')}</div>
        <div class="text-xs text-muted max-w-md">{t('editor.hint_select')}</div>
      </div>
    {:else}
      <table class="w-full text-left border-collapse font-mono text-xs">
        <thead class="sticky top-0 bg-panel border-b border-edge text-muted z-10">
          <tr>
            <th class="w-10 px-2 py-1.5 border-r border-edge text-center text-faint">#</th>
            {#each result.columns as col, colIdx}
              <th
                class={`px-3 py-1.5 border-r border-edge text-fg font-semibold truncate ${
                  isNumericType(result.column_types[colIdx]) ? 'text-right' : ''
                }`}
                title={`${col} ${result.column_types[colIdx] ?? ''}`.trim()}
              >{col}</th>
            {/each}
          </tr>
        </thead>
        <tbody>
          {#each pagedRows as row, idx (idx)}
            <tr class="border-b border-edge hover:bg-hover">
              <td class="px-2 py-1.5 border-r border-edge text-center text-faint text-[11px]">{(currentPage - 1) * pageSize + idx + 1}</td>
              {#each row as cell, colIdx}
                <td
                  class={`px-3 py-1.5 border-r border-edge text-fg2 truncate max-w-xs select-text ${
                    isNumericType(result.column_types[colIdx]) ? 'text-right' : ''
                  }`}
                  title={cell === null || cell === undefined ? undefined : formatCellForDisplay(cell)}
                >
                  {#if cell === null || cell === undefined}
                    <span class="text-faint">NULL</span>
                  {:else}
                    {formatCellForDisplay(cell)}
                  {/if}
                </td>
              {/each}
            </tr>
          {/each}
        </tbody>
      </table>
    {/if}
  </div>

  <!-- Status bar: pagination -->
  {#if result && !plan}
    <div class="h-9 shrink-0 border-t border-edge bg-panel flex items-center justify-between gap-3 whitespace-nowrap px-3 text-[11px] font-mono text-faint">
      <div class="flex items-center gap-3">
        <span class="flex items-center gap-1 text-ok"><CheckCircle2 class="w-3.5 h-3.5" />{t('editor.success')}</span>
        <span class="text-muted">{resultSummary}</span>
        <span class="flex items-center gap-1"><Clock class="w-3 h-3" />{result.execution_time_ms.toFixed(2)} ms</span>
        {#if isExecuting}
          <span class="text-accent flex items-center gap-1.5">
            <span class="w-1.5 h-1.5 rounded-full bg-accent animate-pulse inline-block"></span>
            {t('editor.running')}
          </span>
        {/if}
      </div>

      <div class="flex items-center gap-1">
        <select
          class="bg-app border border-edge rounded px-1.5 py-0.5 text-fg2 focus:outline-none focus:border-accent"
          title={t('grid.rows_per_page')}
          aria-label={t('grid.rows_per_page')}
          value={pageSize}
          onchange={(e) => setPageSize(Number((e.target as HTMLSelectElement).value))}
        >
          {#each [50, 100, 250, 500, 1000] as n}
            <option value={n}>{n}</option>
          {/each}
        </select>

        <button
          class="p-1.5 rounded hover:bg-hover disabled:opacity-30"
          disabled={currentPage <= 1 || isExecuting}
          onclick={() => goToPage(1)}
          title={t('grid.first_page')}
          aria-label={t('grid.first_page')}
        >
          <ChevronsLeft class="w-3.5 h-3.5" />
        </button>
        <button
          class="p-1.5 rounded hover:bg-hover disabled:opacity-30"
          disabled={currentPage <= 1 || isExecuting}
          onclick={() => goToPage(currentPage - 1)}
          title={t('grid.prev_page')}
          aria-label={t('grid.prev_page')}
        >
          <ChevronLeft class="w-3.5 h-3.5" />
        </button>
        <span class="px-1 text-muted">{t('grid.page_of', { page: currentPage, total: totalPages })}</span>
        <button
          class="p-1.5 rounded hover:bg-hover disabled:opacity-30"
          disabled={currentPage >= totalPages || isExecuting}
          onclick={() => goToPage(currentPage + 1)}
          title={t('grid.next_page')}
          aria-label={t('grid.next_page')}
        >
          <ChevronRight class="w-3.5 h-3.5" />
        </button>
        <button
          class="p-1.5 rounded hover:bg-hover disabled:opacity-30"
          disabled={currentPage >= totalPages || isExecuting}
          onclick={() => goToPage(totalPages)}
          title={t('grid.last_page')}
          aria-label={t('grid.last_page')}
        >
          <ChevronsRight class="w-3.5 h-3.5" />
        </button>
      </div>
    </div>
  {/if}
</div>

<style>
  @keyframes query-slide {
    0% {
      transform: translateX(-100%);
    }
    100% {
      transform: translateX(300%);
    }
  }
</style>
