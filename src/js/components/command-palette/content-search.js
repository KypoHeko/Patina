// Full-text search waits for the current build's IPC completion, not a
// notification. Rapid queries share one build; old results cannot be committed.

import { searchContent } from '../../api/content.js';
import { t } from '../../lib/i18n.js';

export const ContentSearchMixin = {
  onContentInput() {
    clearTimeout(this._contentTimer);
    this._contentTimer = setTimeout(() => this.runContentQuery(), 220);
  },

  ensureContentIndexed(root) {
    return this.ensureIndexBuild(root, true);
  },

  onIndexReady(root) {
    if (root === this._root && !this._indexBuild) this.onIndexEvent();
  },

  onIndexError(report) {
    if (!report?.root) return;
    this._contentIndexed.delete(report.root);
    this._contentReady.delete(report.root);
    this._indexedRoots.delete(report.root);
    if (this._root === report.root) {
      this._treeBase = null;
      this._indexBuild = null;
      ++this._scanSeq;
      if (this._open && (this._scope === 'tree' || this._scope === 'content')) {
        this.showHint(`Index unavailable; retry the scan: ${report.error}`);
        this.bus.emit('shortcut:hint', {
          text: `Index build failed; results may be stale: ${report.error}`, type: 'error'
        });
      }
    }
    console.warn('Index build failed; results may be stale:', report.error);
  },

  // Full-text content search: the server already selected the matches,
  // the front end just shows the path and snippet.
  runContentQuery(silent = false) {
    const root = this._root;
    const q = this._query.trim();
    const seq = ++this._scanSeq;
    if (!q) {
      this.showHint(t('palette.hint.content'));
      return;
    }
    if (!silent) {
      // null (not '') so an empty result set — whose signature is '' — still
      // differs from _lastSig and re-renders, clearing the loading spinner.
      this._lastSig = null;
      this._loading = true;
      this.renderResults();
    }
    this.ensureContentIndexed(root)
          .then(() => {
            if (seq !== this._scanSeq || !this._open || root !== this._root) return [];
            return searchContent(root, q, 200);
          })
          .then((hits) => {
            this.commitResults((hits || []).map((h) => ({ ...h, kind: 'file' })), seq);
          })
          .catch((error) => {
            if (seq !== this._scanSeq || !this._open || root !== this._root) return;
            this._contentReady.delete(root);
            this._contentIndexed.delete(root);
            this.showHint(`Search failed: ${error}`);
          });
  },
};
