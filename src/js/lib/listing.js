// Accept the original array format as well as the partial-listing IPC response.
export function listing(value) {
  if (Array.isArray(value)) return { entries: value, skipped: 0 };
  if (!Array.isArray(value?.entries) || !Number.isSafeInteger(value.skipped) || value.skipped < 0) {
    throw new Error('Invalid directory listing');
  }
  return value;
}
