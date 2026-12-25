<script lang="ts">
  import { onMount } from 'svelte';
  import { getCurrentWindow } from '@tauri-apps/api/window';
  import { exit } from '@tauri-apps/plugin-process';
  import { isTauri } from '$lib/api/client';
  import { workspace } from '$lib/stores/workspace.svelte';
  import { confirmDialog } from '$lib/stores/confirm.svelte';
  import { matchesShortcut, shortcutLabel } from '$lib/utils/keyboard';
  import TitleBar from '$lib/components/chrome/TitleBar.svelte';
  import Sidebar from '$lib/components/chrome/Sidebar.svelte';
  import TabBar from '$lib/components/chrome/TabBar.svelte';
  import SqlLogConsole from '$lib/components/chrome/SqlLogConsole.svelte';
  import DataGrid from '$lib/components/panels/DataGrid.svelte';
  import QueryEditor from '$lib/components/panels/QueryEditor.svelte';
  import StructureViewer from '$lib/components/panels/StructureViewer.svelte';
  import AuditPanel from '$lib/components/panels/AuditPanel.svelte';
  import ErDiagram from '$lib/components/panels/ErDiagram.svelte';
  import DashboardPanel from '$lib/components/panels/DashboardPanel.svelte';
  import QuickSwitcherModal from '$lib/components/modals/QuickSwitcherModal.svelte';
  import ConnectionModal from '$lib/components/modals/ConnectionModal.svelte';
  import CodeReviewModal from '$lib/components/modals/CodeReviewModal.svelte';
  import GlobalSearchModal from '$lib/components/modals/GlobalSearchModal.svelte';
  import MaintenanceModal from '$lib/components/modals/MaintenanceModal.svelte';
  import ImportCsvModal from '$lib/components/modals/ImportCsvModal.svelte';
  import ImportSqlModal from '$lib/components/modals/ImportSqlModal.svelte';
  import CreateTableModal from '$lib/components/modals/CreateTableModal.svelte';
  import AiSettingsModal from '$lib/components/modals/AiSettingsModal.svelte';
  import { checkForUpdates } from '$lib/stores/updater';
  import ConfirmDialog from '$lib/components/modals/ConfirmDialog.svelte';
  import Toasts from '$lib/components/chrome/Toasts.svelte';
  import Logo from '$lib/components/chrome/Logo.svelte';
  import { Plus, Terminal } from 'lucide-svelte';
  import { t } from '$lib/i18n/i18n.svelte';

  onMount(() => {
    let disposed = false;
    let unlistenClose: (() => void) | null = null;
    let closeConfirmPending = false;

    const handleBeforeUnload = (e: BeforeUnloadEvent) => {
      if (workspace.hasUnsavedWork()) {
        e.preventDefault();
        e.returnValue = '';
      }
    };
    window.addEventListener('beforeunload', handleBeforeUnload);

    if (isTauri) {
      getCurrentWindow()
        .onCloseRequested(async (event) => {
          event.preventDefault();
          if (closeConfirmPending) return;
          if (workspace.hasUnsavedWork()) {
            closeConfirmPending = true;
            try {
              const ok = await confirmDialog.ask({
                title: t('confirm.quit_title'),
                message: t('confirm.quit_msg'),
                confirmLabel: t('confirm.quit'),
                danger: true,
              });
              if (!ok) return;
            } finally {
              closeConfirmPending = false;
            }
          }
          try {
            await getCurrentWindow().destroy();
          } catch {
            await exit(0);
          }
        })
        .then((unlisten) => {
          if (disposed) unlisten();
          else unlistenClose = unlisten;
        })
        .catch(() => {});
    }

    workspace.init().then(() => {
      // Silent background check; failures (offline) are ignored.
      checkForUpdates(false);
    });

    return () => {
      disposed = true;
      window.removeEventListener('beforeunload', handleBeforeUnload);
      unlistenClose?.();
    };
  });

  let activeTab = $derived(
    workspace.tabs.find((tb) => tb.id === workspace.activeTabId)
  );

  function handleKeyDown(e: KeyboardEvent) {
    if (workspace.hasOpenModal) return;

    if (matchesShortcut(e, 't', { mod: true })) {
      e.preventDefault();
      workspace.openQueryTab();
    } else if (matchesShortcut(e, 'w', { mod: true })) {
      e.preventDefault();
      if (workspace.activeTabId) {
        const tabId = workspace.activeTabId;
        workspace.requestCloseTabs([tabId], () => workspace.closeTab(tabId));
      }
    } else if (matchesShortcut(e, 'j', { mod: true })) {
      e.preventDefault();
      workspace.isLogConsoleOpen = !workspace.isLogConsoleOpen;
    } else if (matchesShortcut(e, 'f', { mod: true, shift: true })) {
      e.preventDefault();
      workspace.isGlobalSearchModalOpen = true;
    } else if (matchesShortcut(e, 'a', { mod: true, shift: true })) {
      e.preventDefault();
      workspace.openAuditTab();
    } else if (matchesShortcut(e, 'e', { mod: true, shift: true })) {
      e.preventDefault();
      workspace.openErdTab();
    } else if (matchesShortcut(e, 'd', { mod: true, shift: true })) {
      e.preventDefault();
      workspace.openDashboardTab();
    }
  }
</script>

<svelte:window onkeydown={handleKeyDown} />

<div class="min-h-[100dvh] h-[100dvh] w-screen flex flex-col bg-app text-fg overflow-hidden select-none">
  <!-- Top: TablePro Native Title Bar -->
  <TitleBar />

  <!-- Center: Workspace (Sidebar + Main Content) -->
  <div class="flex-1 flex overflow-hidden">
    <!-- Sidebar -->
    <Sidebar />

    <!-- Main Content Area -->
    <main class="flex-1 min-w-0 flex flex-col h-full overflow-hidden bg-app">
      <!-- Tab Bar -->
      <TabBar />

      <!-- Active Tab Content -->
      <div class="flex-1 flex flex-col overflow-hidden relative">
        {#if !activeTab}
          <!-- Empty Workspace State -->
          <div class="flex-1 flex flex-col items-center justify-center text-center p-8 text-faint">
            <div class="max-w-md w-full rounded-xl border border-edge bg-panel/60 p-8 flex flex-col items-center space-y-4">
              <Logo class="w-14 h-14 shadow-lg rounded-2xl" />
              <div class="space-y-1.5">
                <h2 class="text-sm font-semibold tracking-tight text-fg">{t('welcome.title')}</h2>
                <p class="text-xs text-muted leading-relaxed max-w-[44ch]">
                  {t('welcome.sub_pre')} <kbd class="px-1.5 py-0.5 rounded bg-elevated border border-edge text-fg2 font-mono text-[11px]">{shortcutLabel('⌘P')}</kbd> {t('welcome.sub_post')}
                </p>
              </div>
              <div class="flex items-center gap-2.5 pt-1">
                <button
                  class="flex items-center gap-1.5 px-3.5 py-1.5 rounded-md bg-accent-strong hover:opacity-95 text-white font-medium text-xs transition-all"
                  onclick={() => workspace.openQueryTab()}
                >
                  <Terminal class="w-3.5 h-3.5" />
                  <span>{t('welcome.new_query')}</span>
                </button>
                <button
                  class="flex items-center gap-1.5 px-3.5 py-1.5 rounded-md bg-elevated hover:bg-hover border border-edge text-fg2 font-medium text-xs transition-all"
                  onclick={() => (workspace.isConnectionModalOpen = true)}
                >
                  <Plus class="w-3.5 h-3.5 text-accent" />
                  <span>{t('conn.title')}</span>
                </button>
              </div>
            </div>
          </div>
        {:else}
          <!-- Keyed per tab + connection: a panel can never carry internal
               state from a previous tab or a replaced session. -->
          {#key activeTab.id + ':' + (activeTab.connectionId ?? '')}
            {#if activeTab.type === 'table' && activeTab.tableName}
              <DataGrid tableName={activeTab.tableName} />
            {:else if activeTab.type === 'structure' && activeTab.tableName}
              <StructureViewer tableName={activeTab.tableName} />
            {:else if activeTab.type === 'audit'}
              <AuditPanel />
            {:else if activeTab.type === 'erd'}
              <ErDiagram />
            {:else if activeTab.type === 'dashboard'}
              <DashboardPanel />
            {:else if activeTab.type === 'query'}
              <QueryEditor tab={activeTab} />
            {/if}
          {/key}
        {/if}
      </div>

      <!-- Real-Time Bottom SQL Log Console -->
      <SqlLogConsole />
    </main>
  </div>

  <!-- Global Modals -->
  <QuickSwitcherModal />
  <ConnectionModal />
  <CodeReviewModal />
  <GlobalSearchModal />
  <MaintenanceModal />
  <ImportCsvModal />
  <ImportSqlModal />
  <CreateTableModal />
  <AiSettingsModal />
  <ConfirmDialog />
  <Toasts />
</div>
