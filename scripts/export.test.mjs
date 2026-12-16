// Offline tests. The stub accepts only SELECT statements and never connects
// to Telegram. Invoke with node --test scripts/export.test.mjs.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { existsSync, mkdtempSync, readFileSync, readdirSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';

const exporter = fileURLToPath(new URL('./export.mjs', import.meta.url));

function fixture(t, broken = false) {
  const dir = mkdtempSync(join(tmpdir(), 'export-test-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const cli = join(dir, 'mock.mjs');
  const target = join(dir, 'snapshot.ndjson');
  writeFileSync(cli, `#!/usr/bin/env node
import { readFileSync } from 'node:fs';
import assert from 'node:assert/strict';
assert.deepEqual(process.argv.slice(2), ['run', 'tasks/readSnapshot', '{}']);
const source = readFileSync('tgcloud/tasks/readSnapshot.js', 'utf8');
assert(!source.includes('running'));
const sql = JSON.parse(source.match(/db\\.all\\((.+)\\);/)[1]);
assert(sql.startsWith('SELECT ') && !sql.includes(';'));
const tables = ['users', 'events', 'emoji_cache', 'settings', 'links',
  'state', 'feedback', 'fbmsgs', 'media_cache', 'rate'];
const rows = Array.from({length: 203}, (_, i) => ({
  _cursor: 3 * i + 1, id: 3 * i + 1, url: 'https://example.org/private/' + i,
}));
let page;
if (sql.includes('UNION ALL')) {
  page = tables.map(name => ({
    name, total: name === 'links' ? rows.length : 0,
    last_id: name === 'links' ? rows.at(-1)._cursor : null,
  }));
} else {
  assert(sql.includes('FROM "links"'));
  const last = Number(sql.match(/rowid > (\\d+)/)?.[1] ?? 0);
  const limit = Number(sql.match(/LIMIT (\\d+)/)[1]);
  page = rows.filter(r => r._cursor > last).slice(0, limit);
  if (${broken} && last > 0) page[0]._cursor = last;
}
console.log('> readSnapshot({})');
console.log('< DREL1:' + JSON.stringify(page) + ':END  3ms');
`, { mode: 0o700 });
  const run = () => spawnSync(process.execPath, [exporter, target], {
    encoding: 'utf8', env: { TGCLOUD_TOKEN: 'offline-stub', TGCLOUD_CLI: cli, PATH: process.env.PATH },
  });
  return { dir, target, run };
}

test('exports multiple non-contiguous pages privately and refuses to overwrite', t => {
  const { target, run } = fixture(t);
  const result = run();
  assert.equal(result.status, 0, result.stderr);
  assert(!result.stdout.includes('example.org') && !result.stdout.includes('offline-stub'));
  assert.equal(statSync(target).mode & 0o077, 0);
  const lines = readFileSync(target, 'utf8').trimEnd().split('\n').map(line => JSON.parse(line));
  assert.equal(lines.shift().counts.links, 203);
  assert.deepEqual(lines.pop(), { complete: true });
  assert.deepEqual(lines.map(p => p.rows.length), [100, 100, 3]);
  assert.deepEqual(lines.at(-1).rows.at(-1), { id: 607, url: 'https://example.org/private/202' });
  assert.notEqual(run().status, 0);
});

test('rejects repeated cursors, does not publish or leave partial files', t => {
  const { dir, target, run } = fixture(t, true);
  const result = run();
  assert.notEqual(result.status, 0);
  assert.equal(existsSync(target), false);
  assert(!result.stderr.includes('example.org'));
  assert.deepEqual(readdirSync(dir), ['mock.mjs']);
});
