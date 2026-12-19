import { invoke } from './invoke.js';

/** Duplicate groups under the current folder (recursive, with a file-count
 *  cap). During hashing the backend emits the 'dups:progress' event. */
export function findDuplicates(dir) {
  return invoke('find_duplicates', { dir });
}

/** Trash only after backend revalidates the selected group and keeper. */
export function removeDuplicates(keeper, paths, size, hash) {
  return invoke('remove_duplicates', { keeper, paths, size, hash });
}
