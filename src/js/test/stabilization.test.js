import { it, expect, vi } from 'vitest';
import { selectInPane } from '../state/panes.js';
import { createStore } from '../core/store.js';
import { initialTabsState, createTab, closeTab } from '../state/tabs.js';
import { NavigationMixin } from '../components/file-panel/navigation.js';
import { buildDirTree } from '../lib/dir-tree.js';
import { listDir } from '../api/fs.js';
import { listing } from '../lib/listing.js';
import { StatusBar } from '../components/status-bar.js';

vi.mock('../api/fs.js', () => ({ listDir: vi.fn() }));

function setup() {
  const store = createStore(initialTabsState());
  const pane = () => store.getState().tabs[0].panes.left;
  const panel = { store, side: 'left', ...NavigationMixin, get _lastPane() { return pane(); } };
  return { panel, store, pane };
}

it('keeps the newest contents and history when old requests fail or finish late', async () => {
  const { panel, pane } = setup();
  const first = Promise.withResolvers();
  const second = Promise.withResolvers();
  listDir.mockReturnValueOnce(first.promise).mockReturnValueOnce(second.promise).mockResolvedValueOnce([]);
  const a = panel.navigate('A');
  const b = panel.navigate('B');
  await panel.navigate('C');
  second.reject(new Error('offline'));
  first.resolve([]);
  await Promise.all([a, b]);
  expect(pane()).toMatchObject({ path: 'C', history: ['C'], error: null, loading: false });
});

it('finishes in the originating tab and never reveals a stale selection in another tab', async () => {
  const { panel, store, pane } = setup();
  listDir.mockResolvedValueOnce([]);
  const result = panel.revealPath('/one/file.txt');
  createTab(store);
  await result;
  expect(pane().loading).toBe(false);
  expect(store.getState().tabs[1].panes.left).toMatchObject({ selected: [], path: '' });
});

it('ignores a closed tab even if its read fails', async () => {
  const { panel, pane, store } = setup();
  listDir.mockRejectedValueOnce('disconnected');
  const result = panel.navigate('lost');
  closeTab(store, store.getState().activeTabId);
  await result;
  expect(pane().error).toBeNull();
});

it('shows a persistent partial warning and clears it on a successful reload', async () => {
  const { panel, pane, store } = setup();
  const mount = document.createElement('div');
  const status = new StatusBar({ store, mount, bus: {} });
  listDir.mockResolvedValueOnce({ entries: [{ path: '/x/y', kind: 'file' }], skipped: 3 });
  await panel.navigate('/x');
  status.render();
  expect(pane().entries).toHaveLength(1);
  expect(mount.querySelector('[role=status]').textContent).toContain('3');
  listDir.mockResolvedValueOnce([]);
  await panel.navigate('/x');
  status.render();
  expect(mount.querySelector('[role=status]')).toBeNull();
});

it('does not silently treat an invalid response as an empty folder', async () => {
  expect(() => listing({ entries: [], skipped: -1 })).toThrow();
  const { panel, pane } = setup();
  listDir.mockResolvedValueOnce([{ path: '/old/item' }]);
  await panel.navigate('/old');
  selectInPane(panel.store, 'left', ['/old/item']);
  listDir.mockRejectedValueOnce('offline');
  await panel.navigate('/x');
  expect(pane()).toMatchObject({ error: 'offline', entries: [], selected: [] });
});

it('marks a partial or unavailable tree as truncated', async () => {
  expect((await buildDirTree(async () => ({ entries: [], skipped: 1 }), '/x')).truncated).toBe(true);
  expect((await buildDirTree(async () => { throw Error('offline'); }, '/x')).truncated).toBe(true);
});

it('keeps bounded, opt-in IPC timings without file names or error text', async () => {
  vi.resetModules();
  const invoke = vi.fn().mockResolvedValue('private');
  vi.stubGlobal('__TAURI__', { core: { invoke } });
  try {
    const api = await import('../api/invoke.js');
    await api.invoke('list_dir');
    expect(api.diagnostics()).toEqual([]);
    api.diagnostics(true);
    for (let i = 0; i < 513; i++) await api.invoke('list_dir', { path: 'private' });
    invoke.mockRejectedValueOnce('private');
    await expect(api.invoke('open_path')).rejects.toThrow('private');
    const rows = api.diagnostics();
    expect(rows.length).toBe(512);
    expect(rows.at(-1)).toMatchObject({ cmd: 'open_path', ok: false });
    expect(JSON.stringify(rows)).not.toContain('private');
    expect(api.diagnostics(false)).toEqual([]);
  } finally { vi.unstubAllGlobals(); }
});

vi.mock('../api/dir_size.js', () => ({ dirSizes: vi.fn(), computeDirSizes: vi.fn() }));
vi.mock('../api/tags.js', () => ({ tagsForPaths: vi.fn(), listTag: vi.fn() }));

it('ignores late tag and size results after changing directories', async () => {
  const { DataMixin } = await import('../components/file-panel/data.js');
  const { tagsForPaths } = await import('../api/tags.js');
  const { dirSizes } = await import('../api/dir_size.js');
  const panel = { ...DataMixin, updateTags: vi.fn(), renderWindow: vi.fn() };
  const tags = Promise.withResolvers();
  const sizes = Promise.withResolvers();
  tagsForPaths.mockReturnValueOnce(tags.promise);
  dirSizes.mockReturnValueOnce(sizes.promise);
  const entries = [{ path: '/x', kind: 'folder' }];
  const a = panel.loadTags(entries);
  const b = panel.loadDirSizes(entries);
  await panel.loadTags([]);
  await panel.loadDirSizes([]);
  tags.resolve({ '/x': ['urgent'] });
  sizes.resolve({ '/x': 17 });
  await Promise.all([a, b]);
  expect(panel._tags).toEqual({});
  expect(panel._dirSizes.size).toBe(0);
});

it('reports a failed size scan and stops the spinner', async () => {
  const { DataMixin } = await import('../components/file-panel/data.js');
  const { computeDirSizes } = await import('../api/dir_size.js');
  computeDirSizes.mockRejectedValueOnce(Error('drive removed'));
  const panel = { ...DataMixin, _lastPane: { path: '/x', entries: [] }, renderWindow: vi.fn(), bus: { emit: vi.fn() } };
  await panel.recalcDirSizes();
  expect(panel._dirComputing).toBe(false);
  expect(panel.bus.emit).toHaveBeenCalledWith('shortcut:hint', expect.objectContaining({ type: 'error', text: expect.stringContaining('drive removed') }));
});
