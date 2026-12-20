# Patina 0.2.0 release acceptance

The numeric Windows installer version is 0.2.0. Until the acceptance record is complete, builds are candidates only; use the Git tag `v0.2.0-rc.1` for the first accepted CI candidate. Do not tag or publish `v0.2.0` until the final gate. CI uploads unsigned installer artifacts; it never creates a public release.

## Automated gate

- [ ] Commit both lockfiles; `npm ci` and `npm run verify:release` pass.
- [ ] `cargo check --locked` and all Rust and JS tests pass on Windows x64.
- [ ] Dependency audit reviewed; no unresolved high/critical npm issues or Rust advisories. Record any other advisory and its disposition.
- [ ] NSIS installer builds, CI artifact and SHA256 are available. Record exact Git SHA, toolchain versions and CI run URL.
- [ ] No changes to tracked source or lockfiles during the build.

## Windows acceptance (test data only)

| Area | Required exercise / expected result | Evidence |
|---|---|---|
| Clean install | Windows 10 and 11 x64 VM, install, launch, reopen, uninstall; no unexpected data loss | pending |
| Upgrade | Install prior 0.1 build in isolated VM; create tags, links and full/zstd/chunked versions; close it, back up entire data directory, install candidate, verify metadata and restored bytes, restart | pending |
| Recovery | Corrupt a test CAS object; audit and restore report failure; existing target remains intact; restore valid snapshot twice to separate paths | pending |
| File operations | Same-volume rename/move, occupied targets, cancellation, locked files, hard links and reparse points, cross-volume restriction; no unintended overwrites or metadata loss | pending |
| Crash/restart | Terminate candidate during test snapshot/index update; restart, audit store and verify database integrity | pending |
| Index/search | Changes during scan, repeated builds, watcher errors, regex and content search, large subtree/limit error; no false ready or lost manual links | pending |
| UI | Both locales, rapid preview selection, PNG/JPEG, damaged/oversize image, SVG disabled, graph add/remove, duplicates | pending |
| Storage protection | Second instance rejected; protected app data mutations refused; all tests against disposable store | pending |
| Performance | Observe RAM and responsiveness on representative large files/directories; record peak and duration | pending |
| Installer | Verify SHA256; inspect unsigned/signing status, install and launch actual bundled artifact | pending |

## Audit disposition and residual risks

- AUD-001/006: no-overwrite recovery mitigates data destruction; path-based legacy history ownership is still ambiguous. Verify UI does not claim ownership; if unsafe behavior remains, block release.
- AUD-002/007–010/013–014: regression tests and Windows file operations required. Single-instance lock does not exclude old versions or external writers.
- AUD-005/008/023: partial guards, not a complete sandbox. Test case-sensitive paths, nested identities, aliases and reparse points; block release on unsafe supported operations.
- AUD-003/004/011/012/015–017/020/027: verify freshness, bounded failure and responsiveness; one watched root, partial lock optimization, output limits remain.
- AUD-018/019/021/022: verify bounded previews and graph consistency; SVG and global Asset Protocol disabled.
- AUD-024–026: workflow, lockfiles, synchronized version; closure requires successful CI and actual committed lockfile.

A checked box requires recorded evidence, not merely a prepared patch. No unresolved P0 or unmitigated P1 in supported workflows. Document remaining limitations. Stable publication requires explicit human approval. Signing is a separate release decision; never represent unsigned artifacts as signed.

## Rollback

Close every instance. Back up the current data directory separately before restoring an earlier backup. Restore the entire pre-upgrade data directory (including DB, WAL if present, CAS and settings) in the isolated test environment; never combine files from incompatible backups. A Git revert or reinstall alone does not downgrade a SQLite schema. Keep user-created post-upgrade data separately and do not overwrite it blindly.

## Stage I • 0.2.x validation record

See [STABILITY.md](STABILITY.md) for reproduction and failure criteria. Evidence from
the source overlay does not sign off a Windows release. Keep installer version 0.2.0.

- [x] Manifest consistency on Linux with Node 24.
- [x] Frontend suite including stale navigation, partial reads, failed size scans and IPC diagnostics.
- [x] Disposable SQLite harness using project migrations, WAL rollback, SQLITE_FULL and invalid database detection.
- [ ] Windows CI including Rust tests and installed NSIS smoke run. Attach workflow URL and commit.
- [ ] Real 0.1 profile upgrade, crash during snapshot, physical device removal, full test volume, Windows 10/11 resource baseline. Attach individual results.
