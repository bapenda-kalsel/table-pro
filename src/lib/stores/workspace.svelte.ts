import type {
  ConnectionProfile,
  Snippet,
  SqlLogEntry,
  StagedCommitPayload,
  StagedDiffSummary,
  TableColumnMetadata,
  TableInfo,
  WorkspaceTab,
} from '$lib/types';
import { api } from '$lib/api';
import { isApprovalCancelled, withProdGuard } from '$lib/api/approval';
import { apiErrorMessage } from '$lib/api/errors';
import { canonicalJson, isSameCellValue } from '$lib/utils/cellValue';
import { t } from '$lib/i18n/i18n.svelte';
import { toasts } from './toast.svelte';
import { confirmDialog } from './confirm.svelte';

function sameEndpoint(a: ConnectionProfile, b: ConnectionProfile): boolean {
  return (
    a.driver === b.driver &&
    (a.host ?? '') === (b.host ?? '') &&
    (a.port ?? 0) === (b.port ?? 0) &&
    (a.database ?? '') === (b.database ?? '') &&
    (a.file_path ?? '') === (b.file_path ?? '')
  );
}

class WorkspaceStore {
  connections = $state<ConnectionProfile[]>([]);
  activeConnection = $state<ConnectionProfile | null>(null);
  isConnected = $state(false);
  isConnecting = $state(false);

  tables = $state<TableInfo[]>([]);
  activeTable = $state<string | null>(null);

  tabs = $state<WorkspaceTab[]>([]);
  activeTabId = $state<string | null>(null);

  sqlLogs = $state<SqlLogEntry[]>([]);
  isLogConsoleOpen = $state(false);

  serverVersion = $state('');

  // Schema cache for SQL autocomplete: tableName -> columns
  schemaCache = $state<Record<string, TableColumnMetadata[]>>({});

  // Monotonic refresh signals so open DataGrid tabs reload after commits/imports/restores
  tableDataVersions = $state<Record<string, number>>({});
  globalDataVersion = $state(0);

  // Modals
  isConnectionModalOpen = $state(false);
  isCodeReviewModalOpen = $state(false);
  isGlobalSearchModalOpen = $state(false);
  isMaintenanceModalOpen = $state(false);
  isQuickSwitcherOpen = $state(false);
  isImportCsvModalOpen = $state(false);
  isImportSqlModalOpen = $state(false);
  isCreateTableModalOpen = $state(false);
  isAiSettingsOpen = $state(false);

  // Local modals registered by panels (e.g. DataGrid bulk edit, ErDiagram FK modal)
  private localModals = $state<string[]>([]);

  // Saved SQL snippets (persisted via vault)
  snippets = $state<Snippet[]>([]);

  // ER diagram node positions: tableName -> {x, y}
  erdPositions = $state<Record<string, { x: number; y: number }>>({});

  // Context of the staged changes currently being reviewed in the diff modal,
  // so the commit uses the real primary keys instead of a hardcoded guess.
  reviewTable = $state<string | null>(null);
  reviewPrimaryKeys = $state<string[]>([]);

  // Staged changes per table
  // Key: tableName, Value: { inserts: [], updates: [], deletes: [] }
  stagedChanges = $state<
    Record<
      string,
      {
        inserts: Record<string, any>[];
        updates: { pk: Record<string, any>; fields: Record<string, any> }[];
        deletes: Record<string, any>[];
      }
    >
  >({});

  stagedDiff = $state<StagedDiffSummary | null>(null);
  isCommitting = $state(false);
  // Exact payload the user reviewed; commit refuses anything different.
  private reviewPayload: StagedCommitPayload | null = null;
  // Bumped on every connect/disconnect: async results issued before the
  // bump are discarded instead of writing into a replaced workspace.
  private epoch = 0;
  private tablesSeq = 0;
  private schemaSeq = 0;

  get sessionEpoch(): number {
    return this.epoch;
  }

  /** True when any modal (global, local, or confirm dialog) is currently open. */
  get hasOpenModal(): boolean {
    return (
      confirmDialog.current !== null ||
      this.localModals.length > 0 ||
      this.isConnectionModalOpen ||
      this.isCodeReviewModalOpen ||
      this.isGlobalSearchModalOpen ||
      this.isMaintenanceModalOpen ||
      this.isQuickSwitcherOpen ||
      this.isImportCsvModalOpen ||
      this.isImportSqlModalOpen ||
      this.isCreateTableModalOpen ||
      this.isAiSettingsOpen
    );
  }

  openLocalModal(id: string) {
    if (!this.localModals.includes(id)) {
      this.localModals.push(id);
    }
  }

  closeLocalModal(id: string) {
    this.localModals = this.localModals.filter((m) => m !== id);
  }

  /**
   * Best-effort post-mutation UI refreshes. Never throws, so a succeeded write
   * is never misreported as failed if a follow-up refresh fails.
   */
  async refreshAfterMutation(opts: {
    tables?: boolean;
    schema?: boolean;
    logs?: boolean;
  }): Promise<void> {
    let firstErr: unknown = null;
    if (opts.tables) {
      try {
        await this.refreshTables();
      } catch (err) {
        firstErr ??= err;
      }
    }
    if (opts.schema) {
      try {
        await this.refreshSchemaCache();
      } catch (err) {
        firstErr ??= err;
      }
    }
    if (opts.logs) {
      try {
        await this.refreshLogs();
      } catch (err) {
        firstErr ??= err;
      }
    }
    if (firstErr !== null) {
      toasts.info(t('common.refresh_failed', { err: apiErrorMessage(firstErr) }));
    }
  }

  bumpTableDataVersion(table?: string) {
    if (table) {
      this.tableDataVersions[table] = (this.tableDataVersions[table] ?? 0) + 1;
    } else {
      this.globalDataVersion += 1;
    }
  }

  /// Staged mutations or unsaved query drafts that switching/disconnecting
  /// would silently drop.
  hasUnsavedWork(): boolean {
    const staged = Object.values(this.stagedChanges).some(
      (s) => s.inserts.length + s.updates.length + s.deletes.length > 0
    );
    return staged || this.tabs.some((tab) => tab.isDirty);
  }

  /// Wipe everything scoped to the previous connection. Only called AFTER
  /// a new connection is proven live (or on explicit disconnect).
  private clearWorkspaceState() {
    this.tables = [];
    this.activeTable = null;
    this.tabs = [];
    this.activeTabId = null;
    this.stagedChanges = {};
    this.stagedDiff = null;
    this.reviewPayload = null;
    this.reviewTable = null;
    this.reviewPrimaryKeys = [];
    this.schemaCache = {};
    this.tableDataVersions = {};
    this.erdPositions = {};
    this.serverVersion = '';
    this.isCodeReviewModalOpen = false;
    this.isGlobalSearchModalOpen = false;
    this.isMaintenanceModalOpen = false;
    this.isQuickSwitcherOpen = false;
    this.isImportCsvModalOpen = false;
    this.isImportSqlModalOpen = false;
    this.isCreateTableModalOpen = false;
    this.localModals = [];
  }

  private syncActiveTable() {
    const tab = this.tabs.find((tb) => tb.id === this.activeTabId);
    this.activeTable = tab?.tableName ?? null;
  }

  setActiveTab(tabId: string) {
    this.activeTabId = tabId;
    this.syncActiveTable();
  }

  async init() {
    await this.refreshConnections();
    this.refreshSnippets();
    // Default open at least 1 connection if exists
    if (this.connections.length > 0 && !this.activeConnection) {
      await this.connect(this.connections[0].id);
    } else if (this.connections.length === 0) {
      // Create a default Demo SQLite in-memory connection
      const demo: ConnectionProfile = {
        id: 'demo-sqlite',
        name: 'Local Demo SQLite',
        driver: 'sqlite',
        environment: 'local',
        file_path: ':memory:',
      };
      await api.saveConnectionProfile(demo);
      await this.refreshConnections();
      const connected = await this.connect(demo.id);
      if (connected) {
        await this.seedDemoData();
      }
    }
  }

  async refreshConnections() {
    this.connections = await api.getConnectionProfiles();
  }

  /// Returns true when the connection became active — callers can gate UX on it.
  /// `password` optionally bypasses the keychain (fresh from the form).
  ///
  /// Switching order matters: confirm unsaved work -> attempt target ->
  /// only on success clear the old workspace and close the old backend session.
  /// Cancelled or failed connections leave the previous workspace fully intact.
  async connect(connectionId: string, password?: string): Promise<boolean> {
    const conn = this.connections.find((c) => c.id === connectionId);
    if (!conn) return false;
    const prevConn = this.activeConnection;
    const switching =
      !!prevConn && (prevConn.id !== connectionId || !sameEndpoint(prevConn, conn));

    if (switching && this.hasUnsavedWork()) {
      const ok = await confirmDialog.ask({
        title: t('confirm.switch_conn_title'),
        message: t('confirm.switch_conn_msg', { name: conn.name }),
        confirmLabel: t('confirm.switch_conn'),
        danger: true,
      });
      if (!ok) return false;
    }

    this.isConnecting = true;
    const epoch = ++this.epoch;
    try {
      await api.connectDatabase(connectionId, password);
      // A newer connect/disconnect started while this one was in flight —
      // its epoch wins; drop this result instead of corrupting the state.
      if (epoch !== this.epoch) return false;

      const prevIdToClose = prevConn && prevConn.id !== connectionId ? prevConn.id : null;

      if (switching) this.clearWorkspaceState();
      this.activeConnection = conn;
      this.isConnected = true;

      if (prevIdToClose) {
        api.disconnectDatabase(prevIdToClose).catch(() => {});
      }

      await this.refreshTables();
      if (epoch !== this.epoch) return false;

      await this.refreshLogs();
      if (epoch !== this.epoch) return false;

      await this.refreshSchemaCache();
      if (epoch !== this.epoch) return false;

      api
        .getServerVersion(connectionId)
        .then((v) => {
          if (epoch === this.epoch && this.activeConnection?.id === connectionId) {
            this.serverVersion = v;
          }
        })
        .catch(() => {
          if (epoch === this.epoch && this.activeConnection?.id === connectionId) {
            this.serverVersion = '';
          }
        });

      // If no tabs open, open default query tab
      if (this.tabs.length === 0) {
        this.openQueryTab();
      }
      return true;
    } catch (err: unknown) {
      if (epoch === this.epoch) {
        toasts.error(t('common.connect_failed') + apiErrorMessage(err));
      }
      return false;
    } finally {
      if (epoch === this.epoch) {
        this.isConnecting = false;
      }
    }
  }

  async disconnect() {
    const conn = this.activeConnection;
    if (conn && this.hasUnsavedWork()) {
      const ok = await confirmDialog.ask({
        title: t('confirm.disconnect_title'),
        message: t('confirm.disconnect_msg', { name: conn.name }),
        confirmLabel: t('confirm.disconnect'),
        danger: true,
      });
      if (!ok) return;
    }
    this.epoch++; // invalidate every in-flight request against the old session
    this.isConnecting = false;
    if (conn) {
      try {
        await api.disconnectDatabase(conn.id);
      } catch (err: unknown) {
        toasts.error(apiErrorMessage(err));
      }
    }
    this.activeConnection = null;
    this.isConnected = false;
    this.clearWorkspaceState();
    await this.refreshAfterMutation({ logs: true });
  }

  async refreshTables() {
    const connId = this.activeConnection?.id;
    if (!connId) return;
    const epoch = this.epoch;
    const seq = ++this.tablesSeq;
    const tables = await api.listTables(connId);
    if (epoch === this.epoch && seq === this.tablesSeq && this.activeConnection?.id === connId) {
      this.tables = tables;
    }
  }

  // ---- Snippets ----
  async refreshSnippets() {
    this.snippets = await api.listSnippets();
  }

  async saveSnippet(name: string, sql: string) {
    const snippet: Snippet = {
      id: 'snip-' + Math.random().toString(36).substring(2, 9),
      name,
      sql,
      created_at: new Date().toISOString(),
    };
    await api.saveSnippet(snippet);
    try {
      await this.refreshSnippets();
    } catch (err: unknown) {
      toasts.info(t('common.refresh_failed', { err: apiErrorMessage(err) }));
    }
  }

  async deleteSnippet(id: string) {
    await api.deleteSnippet(id);
    try {
      await this.refreshSnippets();
    } catch (err: unknown) {
      toasts.info(t('common.refresh_failed', { err: apiErrorMessage(err) }));
    }
  }

  /// Fetch every table's columns once so the SQL editor can autocomplete
  /// real table/column names. Refreshed on connect and after DDL-affecting commits.
  async refreshSchemaCache() {
    const connId = this.activeConnection?.id;
    if (!connId) return;
    const epoch = this.epoch;
    const seq = ++this.schemaSeq;
    const tablesSnapshot = [...this.tables];
    const cache: Record<string, TableColumnMetadata[]> = {};
    for (const tbl of tablesSnapshot) {
      if (epoch !== this.epoch || seq !== this.schemaSeq) return;
      try {
        cache[tbl.name] = await api.getTableSchema(connId, tbl.name);
      } catch {
        cache[tbl.name] = [];
      }
    }
    if (epoch === this.epoch && seq === this.schemaSeq && this.activeConnection?.id === connId) {
      this.schemaCache = cache;
    }
  }

  async refreshLogs() {
    this.sqlLogs = await api.getSqlLogs();
  }

  openTableTab(tableName: string) {
    const existing = this.tabs.find((tb) => tb.type === 'table' && tb.tableName === tableName);
    if (existing) {
      this.setActiveTab(existing.id);
      return;
    }
    const newTab: WorkspaceTab = {
      id: 'tab-' + Math.random().toString(36).substring(2, 9),
      title: tableName,
      type: 'table',
      connectionId: this.activeConnection?.id,
      tableName,
    };
    this.tabs.push(newTab);
    this.setActiveTab(newTab.id);
  }

  openStructureTab(tableName: string) {
    const tabId = 'struct-' + tableName;
    const existing = this.tabs.find((tb) => tb.id === tabId);
    if (existing) {
      this.setActiveTab(existing.id);
      return;
    }
    const newTab: WorkspaceTab = {
      id: tabId,
      title: t('tab.structure', { table: tableName }),
      type: 'structure',
      connectionId: this.activeConnection?.id,
      tableName,
    };
    this.tabs.push(newTab);
    this.setActiveTab(newTab.id);
  }

  openQueryTab(query: string = 'SELECT * FROM users LIMIT 50;') {
    const count = this.tabs.filter((tb) => tb.type === 'query').length + 1;
    const newTab: WorkspaceTab = {
      id: 'tab-query-' + Math.random().toString(36).substring(2, 9),
      title: t('tab.query', { count }),
      type: 'query',
      connectionId: this.activeConnection?.id,
      queryText: query,
    };
    this.tabs.push(newTab);
    this.setActiveTab(newTab.id);
  }

  /// Sync a live editor draft into tab state so dirty-work checks (switch
  /// connection, disconnect, close tab) see the real contents.
  updateTabDraft(tabId: string, text: string) {
    const tab = this.tabs.find((tb) => tb.id === tabId);
    if (!tab || tab.queryText === text) return;
    tab.queryText = text;
    tab.isDirty = true;
  }

  openAuditTab() {
    const existing = this.tabs.find((tb) => tb.type === 'audit');
    if (existing) {
      this.setActiveTab(existing.id);
      return;
    }
    this.tabs.push({ id: 'tab-audit', title: t('tab.audit'), type: 'audit' });
    this.setActiveTab('tab-audit');
  }

  openErdTab() {
    const existing = this.tabs.find((tb) => tb.type === 'erd');
    if (existing) {
      this.setActiveTab(existing.id);
      return;
    }
    this.tabs.push({ id: 'tab-erd', title: t('tab.erd'), type: 'erd' });
    this.setActiveTab('tab-erd');
  }

  openDashboardTab() {
    const existing = this.tabs.find((tb) => tb.type === 'dashboard');
    if (existing) {
      this.setActiveTab(existing.id);
      return;
    }
    this.tabs.push({ id: 'tab-dashboard', title: t('tab.dashboard'), type: 'dashboard' });
    this.setActiveTab('tab-dashboard');
  }

  closeTab(tabId: string) {
    const idx = this.tabs.findIndex((tb) => tb.id === tabId);
    if (idx === -1) return;

    this.tabs.splice(idx, 1);
    if (this.activeTabId === tabId) {
      if (this.tabs.length > 0) {
        this.activeTabId = this.tabs[Math.max(0, idx - 1)].id;
      } else {
        this.activeTabId = null;
      }
    }
    this.syncActiveTable();
  }

  closeOtherTabs(tabId: string) {
    const keep = this.tabs.find((tb) => tb.id === tabId);
    if (!keep) return;
    this.tabs = [keep];
    this.setActiveTab(tabId);
  }

  closeTabsToRight(tabId: string) {
    const idx = this.tabs.findIndex((tb) => tb.id === tabId);
    if (idx === -1) return;
    this.tabs.splice(idx + 1);
    if (!this.tabs.some((tb) => tb.id === this.activeTabId)) {
      this.activeTabId = tabId;
    }
    this.syncActiveTable();
  }

  closeAllTabs() {
    this.tabs = [];
    this.activeTabId = null;
    this.activeTable = null;
  }

  /// Confirmation gate before closing tabs: warns (once) when the tabs being
  /// closed carry staged changes (on table tabs) or unsaved drafts, discards
  /// staged changes for the closed table tabs on confirm, then runs `apply`.
  async requestCloseTabs(tabIds: string[], apply: () => void) {
    const closingTableNames = new Set(
      tabIds
        .map((id) => this.tabs.find((tb) => tb.id === id))
        .filter((tb): tb is WorkspaceTab => !!tb && tb.type === 'table' && !!tb.tableName)
        .map((tb) => tb.tableName!)
    );
    const stagedCount = [...closingTableNames].reduce(
      (n, name) => n + this.getTotalStagedCount(name),
      0
    );
    const dirtyDrafts = tabIds.filter(
      (id) => this.tabs.find((tb) => tb.id === id)?.isDirty
    ).length;
    const riskCount = stagedCount + dirtyDrafts;
    if (riskCount > 0) {
      const ok = await confirmDialog.ask({
        title: t('confirm.close_staged_title'),
        message: t('confirm.close_staged_msg', { count: riskCount }),
        confirmLabel: t('confirm.close_tab'),
        danger: true,
      });
      if (!ok) return;
    }
    for (const name of closingTableNames) {
      this.discardChanges(name);
    }
    apply();
  }

  // Staged changes management (pure read-only to avoid Svelte 5 state_unsafe_mutation)
  getStagedForTable(table: string) {
    return this.stagedChanges[table] ?? { inserts: [], updates: [], deletes: [] };
  }

  private ensureStaged(table: string) {
    if (!this.stagedChanges[table]) {
      this.stagedChanges[table] = { inserts: [], updates: [], deletes: [] };
    }
    return this.stagedChanges[table];
  }

  stageUpdate(
    table: string,
    pkValues: Record<string, any>,
    updatedFields: Record<string, any>,
    originalValues?: Record<string, any>,
  ) {
    const staged = this.ensureStaged(table);
    const pkKey = canonicalJson(pkValues);
    const existingIdx = staged.updates.findIndex((u) => canonicalJson(u.pk) === pkKey);

    if (existingIdx !== -1) {
      const nextFields = {
        ...staged.updates[existingIdx].fields,
        ...updatedFields,
      };
      if (originalValues) {
        for (const [k, orig] of Object.entries(originalValues)) {
          if (k in nextFields && isSameCellValue(nextFields[k], orig)) {
            delete nextFields[k];
          }
        }
      }
      if (Object.keys(nextFields).length === 0) {
        staged.updates.splice(existingIdx, 1);
      } else {
        staged.updates[existingIdx].fields = nextFields;
      }
    } else {
      const filteredFields: Record<string, any> = { ...updatedFields };
      if (originalValues) {
        for (const [k, orig] of Object.entries(originalValues)) {
          if (k in filteredFields && isSameCellValue(filteredFields[k], orig)) {
            delete filteredFields[k];
          }
        }
      }
      if (Object.keys(filteredFields).length > 0) {
        staged.updates.push({ pk: pkValues, fields: filteredFields });
      }
    }
  }

  stageInsert(table: string, newRow: Record<string, any>) {
    const staged = this.ensureStaged(table);
    staged.inserts.push(newRow);
  }

  removeStagedInsert(table: string, index: number) {
    const staged = this.stagedChanges[table];
    if (!staged || index < 0 || index >= staged.inserts.length) return;
    staged.inserts.splice(index, 1);
  }

  stageDelete(table: string, pkValues: Record<string, any>) {
    const staged = this.ensureStaged(table);
    const pkKey = canonicalJson(pkValues);
    if (staged.deletes.some((d) => canonicalJson(d) === pkKey)) return;
    staged.deletes.push(pkValues);
  }

  discardChanges(table: string) {
    if (this.stagedChanges[table]) {
      this.stagedChanges[table] = { inserts: [], updates: [], deletes: [] };
    }
    if (this.reviewTable === table) {
      this.reviewPayload = null;
      this.reviewTable = null;
      this.reviewPrimaryKeys = [];
      this.stagedDiff = null;
      this.isCodeReviewModalOpen = false;
    }
  }

  getTotalStagedCount(table: string): number {
    const staged = this.stagedChanges[table];
    if (!staged) return 0;
    return staged.inserts.length + staged.updates.length + staged.deletes.length;
  }

  private buildStagedPayload(table: string, primaryKeys: string[]): StagedCommitPayload | null {
    if (!this.activeConnection) return null;
    const staged = $state.snapshot(this.getStagedForTable(table));
    return structuredClone({
      connection_id: this.activeConnection.id,
      table_name: table,
      primary_keys: [...primaryKeys],
      inserts: staged.inserts,
      updates: staged.updates.map((u) => ({
        primary_key_values: u.pk,
        updated_fields: u.fields,
      })),
      deletes: staged.deletes,
    });
  }

  async previewStaged(table: string, primaryKeys: string[]) {
    const payload = this.buildStagedPayload(table, primaryKeys);
    if (!payload) return;
    const epoch = this.epoch;
    try {
      const diff = await api.previewStagedChanges(payload);
      if (epoch !== this.epoch) return;
      this.reviewPayload = payload;
      this.reviewTable = table;
      this.reviewPrimaryKeys = primaryKeys;
      this.stagedDiff = diff;
      this.isCodeReviewModalOpen = true;
    } catch (err: unknown) {
      if (epoch === this.epoch) {
        toasts.error(t('common.preview_failed') + apiErrorMessage(err));
      }
    }
  }

  async commitStaged(table: string, primaryKeys: string[]) {
    // No implicit retry/double-execution: a second click while a commit is
    // in flight is ignored, and any payload change after preview forces a
    // fresh review instead of silently committing different statements.
    if (this.isCommitting) return;
    const payload = this.buildStagedPayload(table, primaryKeys);
    if (!payload) return;

    if (!this.reviewPayload || canonicalJson(payload) !== canonicalJson(this.reviewPayload)) {
      if (this.reviewPayload) {
        toasts.info(t('review.stale'));
      }
      await this.previewStaged(table, primaryKeys);
      return;
    }

    const epoch = this.epoch;
    let committed = false;
    this.isCommitting = true;
    try {
      await withProdGuard((tok) => api.commitStagedChanges(payload, tok));
      committed = true;
      if (epoch !== this.epoch) return;
      this.discardChanges(table);
      this.bumpTableDataVersion(table);
    } catch (err: unknown) {
      if (isApprovalCancelled(err)) return;
      if (epoch === this.epoch) {
        toasts.error(t('common.commit_failed') + apiErrorMessage(err));
      }
    } finally {
      this.isCommitting = false;
    }

    if (committed && epoch === this.epoch) {
      await this.refreshAfterMutation({ tables: true, logs: true });
    }
  }

  private async seedDemoData() {
    if (!this.activeConnection) return;
    const connId = this.activeConnection.id;
    const seedSql = `
      CREATE TABLE IF NOT EXISTS users (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        name TEXT NOT NULL,
        email TEXT UNIQUE,
        role TEXT DEFAULT 'developer',
        balance REAL DEFAULT 1500.50,
        is_active INTEGER DEFAULT 1,
        created_at DATETIME DEFAULT CURRENT_TIMESTAMP
      );

      CREATE TABLE IF NOT EXISTS projects (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        user_id INTEGER,
        title TEXT NOT NULL,
        status TEXT DEFAULT 'in_progress',
        budget REAL,
        FOREIGN KEY (user_id) REFERENCES users(id)
      );

      INSERT OR IGNORE INTO users (id, name, email, role, balance, is_active) VALUES
      (1, 'John Doe', 'john@company.com', 'admin', 5400.00, 1),
      (2, 'Jane Miller', 'jane@design.io', 'lead_designer', 4200.75, 1),
      (3, 'Robert Fox', 'robert@backend.net', 'developer', 3100.00, 1),
      (4, 'Emily Watson', 'emily@qa.org', 'qa_engineer', 2800.50, 0),
      (5, 'David Kim', 'david@security.co', 'devops', 4850.00, 1);

      INSERT OR IGNORE INTO projects (id, user_id, title, status, budget) VALUES
      (1, 1, 'TablePro Desktop App', 'in_progress', 15000),
      (2, 3, 'High Performance SMT Engine', 'completed', 32000),
      (3, 5, 'Cloud Infrastructure Setup', 'in_progress', 8500);
    `;
    await withProdGuard((tok) => api.executeQuery(connId, seedSql, tok));
    await this.refreshTables();
  }
}

export const workspace = new WorkspaceStore();
