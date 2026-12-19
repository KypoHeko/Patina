import { invoke } from './invoke.js';

/** Start/update the live index of a root: background build + recursive
 *  watching with incremental updates. Resolves after a successful full build.
 *  content=true — also maintain the content index; force=true — rebuild. */
export function startIndex(root, content = false, force = false) {
  return invoke('start_index', { root, content, force });
}

/** Rebuild names, text and derived edges for the subtree from disk. */
export function rebuildEdges(root) {
  return invoke('rebuild_edges', { root });
}
