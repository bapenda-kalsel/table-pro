import { beforeEach, describe, expect, it, vi } from 'vitest';
import { workspace } from './workspace.svelte';
import { toasts } from './toast.svelte';
import { api } from '$lib/api';

describe('WorkspaceStore staged snapshot, post-mutation refresh, and local modals', () => {
  beforeEach(() => {
    vi.restoreAllMocks();
    workspace.activeConnection = {
      id: 'conn-1',
      name: 'Test DB',
      driver: 'sqlite',
      environment: 'local',
      file_path: ':memory:',
    };
    workspace.isConnected = true;
    workspace.stagedChanges = {};
    workspace.stagedDiff = null;
    workspace.isCodeReviewModalOpen = false;
    workspace.closeLocalModal('datagrid-bulk-edit');
    workspace.closeLocalModal('erd-fk-modal');
    toasts.items = [];
  });

  it('snapshots staged inserts on preview so mutating live row forces re-review instead of committing unreviewed data', async () => {
    const previewSpy = vi.spyOn(api, 'previewStagedChanges').mockResolvedValue({
      insert_count: 1,
      update_count: 0,
      delete_count: 0,
      generated_sql: ['INSERT INTO "users" ("name") VALUES (\'abc\');'],
    });
    const commitSpy = vi.spyOn(api, 'commitStagedChanges');

    const row = { name: 'abc' };
    workspace.stageInsert('users', row);

    await workspace.previewStaged('users', ['id']);
    expect(previewSpy).toHaveBeenCalledTimes(1);

    // Mutate the live staged insert row AFTER preview (simulating typing behind review modal)
    const liveRow = workspace.getStagedForTable('users').inserts[0];
    liveRow.name = 'abcxyz';

    await workspace.commitStaged('users', ['id']);

    // Commit MUST NOT execute with unreviewed 'abcxyz'; instead preview is re-triggered
    expect(commitSpy).not.toHaveBeenCalled();
    expect(previewSpy).toHaveBeenCalledTimes(2);
    expect(previewSpy.mock.calls[1][0].inserts[0].name).toBe('abcxyz');
  });

  it('treats commitStaged as succeeded even when follow-up refresh fails', async () => {
    vi.spyOn(api, 'previewStagedChanges').mockResolvedValue({
      insert_count: 1,
      update_count: 0,
      delete_count: 0,
      generated_sql: ['INSERT INTO "users" ("name") VALUES (\'alice\');'],
    });
    const commitSpy = vi.spyOn(api, 'commitStagedChanges').mockResolvedValue({
      columns: [],
      column_types: [],
      rows: [],
      execution_time_ms: 1,
      affected_rows: 1,
      total_rows: 1,
    });
    vi.spyOn(api, 'listTables').mockRejectedValue(new Error('network hiccup'));
    vi.spyOn(api, 'getSqlLogs').mockResolvedValue([]);

    const prevVersion = workspace.tableDataVersions['users'] ?? 0;
    workspace.stageInsert('users', { name: 'alice' });
    await workspace.previewStaged('users', ['id']);
    await workspace.commitStaged('users', ['id']);

    expect(commitSpy).toHaveBeenCalledTimes(1);
    // Staged changes discarded and grid invalidated immediately
    expect(workspace.getTotalStagedCount('users')).toBe(0);
    expect(workspace.tableDataVersions['users']).toBe(prevVersion + 1);
    expect(workspace.isCodeReviewModalOpen).toBe(false);
    // No "Commit failed" error toast; only a secondary refresh notice
    expect(toasts.items.some((i) => i.kind === 'error')).toBe(false);
    expect(toasts.items.some((i) => i.kind === 'info' && i.message.includes('network hiccup'))).toBe(true);
  });

  it('tracks local modals centrally in hasOpenModal and clears them on close', () => {
    expect(workspace.hasOpenModal).toBe(false);

    workspace.openLocalModal('datagrid-bulk-edit');
    expect(workspace.hasOpenModal).toBe(true);

    // Idempotent duplicate registration
    workspace.openLocalModal('datagrid-bulk-edit');
    workspace.closeLocalModal('datagrid-bulk-edit');
    expect(workspace.hasOpenModal).toBe(false);

    workspace.openLocalModal('erd-fk-modal');
    expect(workspace.hasOpenModal).toBe(true);
    workspace.closeLocalModal('erd-fk-modal');
    expect(workspace.hasOpenModal).toBe(false);
  });

  it('supports distinct big-integer string primary keys in staged updates and deletes', () => {
    workspace.stageUpdate('events', { id: '9007199254740992' }, { note: 'first' });
    workspace.stageUpdate('events', { id: '9007199254740993' }, { note: 'second' });
    workspace.stageDelete('events', { id: '9007199254740993' });

    const staged = workspace.getStagedForTable('events');
    expect(staged.updates).toHaveLength(2);
    expect(staged.deletes).toHaveLength(1);
    expect(staged.deletes[0].id).toBe('9007199254740993');
  });

  it('preserves explicit null and empty-string (auto default) values in staged insert snapshots', async () => {
    const previewSpy = vi.spyOn(api, 'previewStagedChanges').mockResolvedValue({
      insert_count: 1,
      update_count: 0,
      delete_count: 0,
      generated_sql: ['INSERT INTO "users" ("name", "bio") VALUES (\'alice\', NULL);'],
    });

    workspace.stageInsert('users', { id: '', name: 'alice', bio: null });
    await workspace.previewStaged('users', ['id']);

    expect(previewSpy).toHaveBeenCalledTimes(1);
    expect(previewSpy.mock.calls[0][0].inserts[0]).toEqual({
      id: '',
      name: 'alice',
      bio: null,
    });
  });
});
