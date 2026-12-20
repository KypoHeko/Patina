// FilePanel — async data loading for the current listing: tags and folder sizes.
// Mixed into FilePanel.prototype.

import { t } from '../../lib/i18n.js';
import { tagsForPaths } from '../../api/tags.js';
import { computeDirSizes, dirSizes } from '../../api/dir_size.js';

export const DataMixin = {
  async loadTags(entries) {
    const token = this._tagLoad = Symbol();
    if (!entries.length) { this._tags = {}; return; }
    try {
      const map = await tagsForPaths(entries.map((e) => e.path));
      if (token !== this._tagLoad) return;
      this._tags = map || {};
      this.updateTags();
    } catch {
      if (token !== this._tagLoad) return;
      this._tags = {};
      this.updateTags();
      this.bus.emit('shortcut:hint', { type: 'warn', text: t('panel.tagsUnavailable') });
    }
  },

  /** Recompute the sizes of all folders in the current directory (the ∑ button).
   *  While the walk runs a spinner spins on the folders; numbers fill in on completion. */
  async recalcDirSizes() {
    const root = this._lastPane && this._lastPane.path;
    if (!root || root.startsWith('tag:')) return; // tag folders are not on disk
    if (this._dirComputing) return;
    const token = this._sizeJob = Symbol();
    this._sizeLoad = null;
    this._dirComputing = true;
    this._dirSizes = new Map(); // recompute — clear the shown values
    this.renderWindow(); // show spinners on folders
    try {
      await computeDirSizes(root);
    } catch (error) {
      if (token !== this._sizeJob) return;
      this.bus.emit('shortcut:hint', { type: 'error', text: t('panel.sizeFailed', { msg: error?.message ?? String(error) }) });
    }
    if (token !== this._sizeJob) return;
    this._dirComputing = false;
    await this.loadDirSizes(this._lastPane ? this._lastPane.entries : []);
  },

  /** Fetch already-computed folder sizes for the current list and show them. */
  async loadDirSizes(entries) {
    const token = this._sizeLoad = Symbol();
    const folders = (entries || []).filter((e) => e.kind === 'folder').map((e) => e.path);
    if (!folders.length) {
      this._dirSizes = new Map();
      this.renderWindow();
      return;
    }
    try {
      const map = await dirSizes(folders);
      if (token !== this._sizeLoad) return;
      this._dirSizes = new Map(Object.entries(map || {}));
    } catch {
      if (token !== this._sizeLoad) return;
      this._dirSizes = new Map();
    }
    this.renderWindow();
  },
};
