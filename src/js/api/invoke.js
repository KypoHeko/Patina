// The single point of contact with Tauri.
// No other module should touch window.__TAURI__ directly.

const tauri = window.__TAURI__;

// Opt-in, bounded and local. Keep only command names, outcomes and elapsed times.
let samples;
export function diagnostics(enabled) {
  if (enabled === true) samples = [];
  if (enabled === false) samples = undefined;
  return samples?.map(row => ({ ...row })) ?? [];
}

if (!tauri) {
  console.warn('[patina] window.__TAURI__ is unavailable — the page is open outside a Tauri window.');
}

/**
 * Call a Rust command with unified error handling.
 * @param {string} cmd  Command name (as in generate_handler!)
 * @param {Record<string, unknown>} [args]
 * @returns {Promise<*>}
 */
export async function invoke(cmd, args = {}) {
  if (!tauri?.core?.invoke) {
    throw new Error('Tauri API unavailable. Run the app via `cargo tauri dev`.');
  }
  try {
    if (!samples) return await tauri.core.invoke(cmd, args);
    const target = samples;
    const start = performance.now();
    let ok = false;
    try {
      const result = await tauri.core.invoke(cmd, args);
      ok = true;
      return result;
    } finally {
      if (target.length === 512) target.shift();
      target.push({ cmd, ok, ms: performance.now() - start });
    }
  } catch (err) {
    // Rust serializes the error into a string (see error.rs).
    const message = typeof err === 'string' ? err : err?.message ?? String(err);
    throw new Error(`[${cmd}] ${message}`);
  }
}

/**
 * Turn an absolute file path into a URL the webview can load directly through
 * Tauri's asset protocol. Far cheaper than streaming bytes over IPC + base64,
 * and the result is cached by the web engine.
 * Returns '' when the API is unavailable (outside a Tauri window / in tests).
 */
export function assetUrl(path) {
  if (!path || !tauri?.core?.convertFileSrc) return '';
  try {
    return tauri.core.convertFileSrc(path);
  } catch {
    return '';
  }
}
