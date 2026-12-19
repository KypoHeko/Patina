import { describe, it, expect, vi } from 'vitest';
import { readPreview } from '../api/fs.js';
import { PreviewPanel } from '../components/preview-panel.js';
import { createStore } from '../core/store.js';
import { createEventBus } from '../core/event-bus.js';
import { initialTabsState } from '../state/tabs.js';

vi.mock('../api/invoke.js', () => ({
  invoke: vi.fn(),
  assetUrl: (p) => (p ? 'asset://localhost/' + encodeURIComponent(p) : ''),
}));
vi.mock('../api/fs.js', () => ({ readPreview: vi.fn().mockResolvedValue(null) }));
vi.mock('../api/versions.js', () => ({
  snapshotVersion: vi.fn(),
  listVersions: vi.fn().mockResolvedValue([]),
  restoreVersion: vi.fn(),
  deleteVersion: vi.fn(),
}));
vi.mock('../api/tags.js', () => ({ tagsForPaths: vi.fn().mockResolvedValue({}) }));

function makePanel() {
  const mount = document.createElement('div');
  document.body.appendChild(mount);
  const panel = new PreviewPanel({ mount, store: createStore({ ...initialTabsState() }), bus: createEventBus() });
  panel.init();
  panel._open = true;
  panel._versions = [];
  panel._currentVerId = null;
  return panel;
}

describe('PreviewPanel — image source', () => {
  it('uses bounded JPEG data instead of a local asset URL', () => {
    const panel = makePanel();
    panel._path = '/pics/p.png';
    panel._preview = { kind: 'image', name: 'p.png', thumbPath: '/cache/abc.jpg', dataUrl: 'data:image/jpeg;base64,XYZ=', size: 1, modified: 1, created: 1 };
    panel.renderFrame();

    const img = panel.mount.querySelector('.pv__img');
    expect(img).toBeTruthy();
    expect(img.getAttribute('src')).toBe('data:image/jpeg;base64,XYZ=');
  });

  it('rejects SVG data URLs', () => {
    const panel = makePanel();
    panel._path = '/pics/v.svg';
    panel._preview = { kind: 'image', name: 'v.svg', thumbPath: null, dataUrl: 'data:image/svg+xml;base64,XYZ', size: 1, modified: 1, created: 1 };
    panel.renderFrame();

    const img = panel.mount.querySelector('.pv__img');
    expect(img.getAttribute('src')).toBe('');
  });
});


describe('PreviewPanel — request ordering', () => {
  it('does not replace a newer preview with a late same-path response', async () => {
    const panel = makePanel();
    panel._path = '/pics/p.png';
    let finishOld;
    readPreview.mockImplementationOnce(() => new Promise(resolve => { finishOld = resolve; }));
    readPreview.mockResolvedValueOnce({ kind: 'text', name: 'new', text: 'new' });
    const old = panel.refreshPreview();
    await panel.refreshPreview();
    finishOld({ kind: 'text', name: 'old', text: 'old' });
    await old;
    expect(panel._preview.text).toBe('new');
  });
});
