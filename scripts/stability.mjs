// Node 24. Uses only newly created scratch files. No application profile or network.
import { DatabaseSync } from 'node:sqlite';
import { mkdtempSync, rmSync, readdirSync, readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { tmpdir } from 'node:os';
import { spawnSync } from 'node:child_process';
import assert from 'node:assert/strict';

const schema = new URL('../src-tauri/src/index/schema/', import.meta.url);
const migrations = readdirSync(schema).filter(n => n.endsWith('.sql')).sort();
const root = mkdtempSync(join(tmpdir(), 'patina-check-'));
const file = join(root, 'test.db');
let db;
function open() {
  db = new DatabaseSync(file);
  db.exec('PRAGMA foreign_keys=ON; PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL');
}
function migrate(to) {
  for (let i = db.prepare('PRAGMA user_version').get().user_version; i < to; i++) {
    assert.equal(Number(migrations[i].slice(0, 4)), i + 1);
    const sql = readFileSync(new URL(migrations[i], schema), 'utf8');
    db.exec('BEGIN;\n' + sql + '\nPRAGMA user_version=' + (i + 1) + '; COMMIT;');
  }
}
function check() {
  assert.equal(db.prepare('PRAGMA integrity_check').get().integrity_check, 'ok');
  assert.equal(db.prepare('PRAGMA foreign_key_check').all().length, 0);
  assert.equal(db.prepare('SELECT tag_id FROM file_tags').get().tag_id, 'urgent');
  assert.equal(db.prepare('SELECT hash FROM versions').get().hash, 'legacy');
  assert.equal(db.prepare('SELECT kind FROM file_edges').get().kind, 'manual');
}
try {
  open();
  migrate(4);
  db.exec("INSERT INTO file_tags VALUES ('a','urgent'); INSERT INTO versions(path,ts,size,hash) VALUES('a',1,1,'legacy'); INSERT INTO relationships VALUES('a','b')");
  migrate(migrations.length);
  check();
  db.close();
  // Deliberately exit a child with uncommitted DDL and data. Force WAL page spill.
  const crash = spawnSync(process.execPath, ['--input-type=module', '-e', `
    import { DatabaseSync } from 'node:sqlite';
    const db = new DatabaseSync(process.argv[1]);
    db.exec("PRAGMA cache_size=8; BEGIN; DELETE FROM file_tags; CREATE TABLE interrupted(x); INSERT INTO interrupted VALUES(zeroblob(2097152))");
    process.exit(71);
  `, file], { timeout: 30000 });
  assert.equal(crash.status, 71, String(crash.stderr));
  open();
  check();
  assert.equal(db.prepare("SELECT count(*) AS n FROM sqlite_master WHERE name='interrupted'").get().n, 0);
  // A page cap exercises SQLITE_FULL without filling the user's volume.
  const pages = db.prepare('PRAGMA page_count').get().page_count;
  db.exec('PRAGMA max_page_count=' + pages);
  assert.throws(() => db.exec("INSERT INTO file_tags(path,tag_id) VALUES(zeroblob(4194304),'x')"), e => e.errcode === 13);
  check();
  db.close();
  const bad = join(root, 'bad.db');
  writeFileSync(bad, Buffer.alloc(4096, 42));
  db = new DatabaseSync(bad, { readOnly: true });
  assert.throws(() => db.prepare('PRAGMA integrity_check').all(), e => e.errcode === 26);
  db.close();
  open();
  const insert = db.prepare('INSERT INTO file_index(path,name,name_lower,is_dir,size,mtime,ext) VALUES(?,?,?,0,1,1,?)');
  const start = performance.now();
  db.exec('BEGIN');
  for (let i = 0; i < 50000; ++i) {
    const name = 'item-' + String(i).padStart(5, '0') + '.txt';
    insert.run('/test/' + name, name, name, 'txt');
  }
  db.exec('COMMIT');
  const insertMs = Math.round(performance.now() - start);
  const query = db.prepare("SELECT path,name,is_dir,size,mtime,ext FROM file_index WHERE path>=? AND path<? AND name_lower LIKE ? ESCAPE '\\' ORDER BY path LIMIT ?");
  const timings = [];
  for (let i = 0; i < 105; i++) {
    const t = performance.now();
    const rows = query.all('/test/', '/test0', '%-' + String(i % 50).padStart(2, '0') + '%', 2000);
    const ms = performance.now() - t;
    assert.equal(rows.length, 1000);
    if (i >= 5) timings.push(ms);
  }
  check();
  timings.sort((a,b) => a-b);
  console.log(JSON.stringify({ platform: process.platform, node: process.version, migrations: migrations.length,
    walRollback: true, sqliteFull: true, corruptDbDetected: true, rows: 50000, insertMs,
    queries: timings.length, p50Ms: +timings[49].toFixed(2), p95Ms: +timings[94].toFixed(2),
    peakNodeRSSKiB: process.resourceUsage().maxRSS }, null, 2));
} finally {
  if (db?.isOpen) db.close();
  rmSync(root, { recursive: true, force: true, maxRetries: 3 });
}
