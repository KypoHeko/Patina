<div align="center">

# 🌿 Patina

**Experimental file manager**

`0.2.0` release candidate · Windows 10/11 · Rust + Tauri 2 · vanilla HTML/CSS/JS

![alt text](images/readme.png)

</div>

---

## Why

Patina is an attempt to build a tool designed **around an index, not around a file list**: search, tags, a relationship graph, duplicate detection, and version history for any files, not just code.

---

## Features

### Navigation
- **Browser-style tabs** with state persistence and reopening of closed tabs (`Ctrl+Shift+T`).
- **Two panes** with independent navigation, breadcrumbs, and a draggable divider.
- **Virtualized list** — smooth performance on directories with tens of thousands of files.
- **Full keyboard navigation** — arrows, `Home`/`End`, `Enter` to open, `Backspace` to go up, `Shift+Arrow` to extend the selection (see [Hotkeys](#hotkeys)).
- **Right-click context menu** — open, show in Explorer, rename, tag, find duplicates, delete; the empty-area menu creates a folder.
- **Native file icons** (like in Explorer), loaded lazily.
- Columns: name, type, tags, size (including computed folder sizes), modified date.

### Search — command palette (`Ctrl+K`)
- Three search scopes: **current folder**, **whole subtree**, **file contents**.
- **Regular expression** mode.
- Tag filter (intersection, AND).

### Organization
- **Color-coded tags**: Urgent, In progress, Done, Reference, Archive.
- **Tag cloud** in the sidebar with counters.
- **Quick access** (Home, Desktop, Documents, Downloads) — editable.
- **Storage indicators**: volume labels, media type (SSD/HDD), used/total.

### Smart tools
- **Relationship graph** (`Ctrl+G`) — an interactive canvas graph of dependencies and back-references between files.
- **Duplicate finder** (`Ctrl+D`) — grouping by content hash (BLAKE3), with Keep/Delete actions.
- **Version history** — from the preview panel: snapshot any file, browse a timeline, recover to a non-overwriting path, and delete version records; retained CAS data is not automatically garbage-collected.
- **Preview** — image thumbnails and text, plus a file info panel (metadata, tags, versions).

### File operations
- Copy, move, rename, create folders.
- **Drag-and-drop** — drag entries between panes or onto a folder to copy/move them.
- Delete via native Windows `IFileOperation`, requesting the Recycle Bin; read system warnings carefully and cancel if permanent deletion is offered.
- Name-conflict detection; overwriting during copy or move is disabled.
- Open in the default app and "Show in Explorer".

### Appearance and language
- **Themes** — three palettes, switchable from the title bar and remembered between sessions: Dark Emerald (default), Warm Gold, and Light Blue.
- **Interface localization** — English and Russian. The language is auto-detected on first launch (browser locale, Russian by default), can be switched in the UI, and is remembered.

### Live index
- USN Journal synchronization is deferred; the current release uses scans and file watching.
- Real-time change watching (`notify`).
- Background aggregation of folder sizes.

---

## Hotkeys

### Global
| Combo | Action |
|---|---|
| `Ctrl+K` | Search / command palette |
| `Ctrl+D` | Duplicate finder |
| `Ctrl+G` | Relationship graph |
| `Ctrl+T` | New tab |
| `Ctrl+W` | Close tab |
| `Ctrl+Shift+T` | Reopen closed tab |
| `Ctrl+Shift+N` | Create folder |
| `Delete` | Delete selection to the Recycle Bin |

### List navigation
| Key | Action |
|---|---|
| `↑` / `↓` | Move the selection |
| `Home` / `End` | Jump to the first / last entry |
| `Shift+↑` / `Shift+↓` | Extend the selection |
| `Enter` | Open the file or enter the folder |
| `Backspace` | Go up to the parent folder |
| `Escape` | Close the palette / menu / dialog |

---

## Technology

| Layer | Stack |
|---|---|
| Backend | Rust, Tauri 2 |
| Index | SQLite (rusqlite, WAL), 17 migrations |
| Hashing | BLAKE3 |
| Versions | content-addressed storage: full / zstd with a dictionary / chunked deduplication |
| Platform | WinAPI (`windows`): native icons, Recycle Bin, volumes, USN Journal |
| Frontend | vanilla HTML/CSS/JS, native ES modules (no bundler) |
| i18n | built-in dictionary (English, Russian), no runtime dependencies |
| Tests | Vitest (frontend) + `cargo test` (backend) |

Architecture: the frontend talks to the backend **only** through a thin layer of `invoke` wrappers (`src/js/api/`). State is a single observable store plus an event bus. The backend is split into layers: commands (IPC) → services (fs/index/indexer) → repositories → models; platform-specific code is isolated behind `cfg` flags.

Security: CSP, `freezePrototype`, disabled native drag-drop, minimal capabilities (`core:default`), disabled global Asset Protocol, bounded IPC previews and filesystem mutation guards. These controls are not a complete sandbox.

---

## Build and run

**Requires:** current stable Rust with MSVC, Node.js 24 LTS (frontend tests), Tauri CLI 2.11.2, [Tauri system dependencies](https://tauri.app/start/prerequisites/).

```powershell
# Install the CLI
cargo install tauri-cli --version 2.11.2 --locked

# Run in development mode
cargo tauri dev

# Release build (installer)
cargo tauri build --bundles nsis -- --locked

# Frontend tests
npm ci
npm run verify:release
npm test

# Backend tests
cargo test --manifest-path src-tauri/Cargo.toml --locked
```

---

## Project structure

```
patina/
├── src/                 # frontend (vanilla)
│   ├── index.html
│   ├── js/
│   │   ├── api/         # the only boundary with Tauri (invoke wrappers)
│   │   ├── core/        # store, event bus, base Component, shortcuts
│   │   ├── components/  # UI components
│   │   ├── state/       # state slices
│   │   ├── lib/         # helpers (format, virtualization, regex, icons, i18n, theme)
│   │   ├── config/      # tags, keymap, locale dictionaries
│   │   └── test/        # Vitest tests
│   └── styles/          # theme tokens + per-component CSS
└── src-tauri/           # backend (Rust)
    └── src/
        ├── commands/    # thin IPC command layer
        ├── fs/          # file operations
        ├── index/       # SQLite index, repositories, migrations
        ├── indexer/     # background workers (scan, USN, hashes, links)
        ├── platform/    # OS specifics (WinAPI)
        └── models/      # domain structs
```

---

## Status

**0.2.0 — release candidate until QA is signed off.** Windows x64 is the supported release target; Windows 10/11 require manual acceptance. See [release checklist](docs/RELEASE-QA.md).

### Known limitations
- The "Cloud" storage type is not detected yet (shown as a plain "Disk").
- The duplicate finder and content index work over the subtree of the active root.
- Restoring a version never overwrites an existing file; recovery produces a separate copy when needed. Legacy history is path-based and may belong to a previous file.
- SVG preview, overwriting destinations and some reparse-point / cross-volume operations are restricted.
- The full index has explicit resource limits; exceeding them requires a smaller root. Only one recursive index root is actively watched.
- CAS garbage collection and full automatic identity reconciliation are deferred.
- Installers are unsigned unless a separate signing process is configured; do not bypass OS warnings.
- Interface localization covers English and Russian only.

### Upgrading from 0.1
Close all Patina processes and back up the entire application data directory (including SQLite and CAS) before upgrading. Keep the backup until acceptance is complete. Downgrading the executable does not roll back the database schema. Never run old and new builds against the same active store.

---

## License

Dual-licensed under either of:

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT License ([LICENSE-MIT](LICENSE-MIT))

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in this project, as defined in the Apache-2.0 license, shall be
dual-licensed as above, without any additional terms or conditions.
