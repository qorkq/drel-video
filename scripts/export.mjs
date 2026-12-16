// Run a read-only task in a disposable project. The deployed bot and the
// operator's local tgcloud working tree are never edited.
import { spawnSync } from 'node:child_process';
import {
  closeSync, existsSync, fsyncSync, linkSync, mkdirSync, mkdtempSync,
  openSync, rmSync, unlinkSync, writeFileSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { randomUUID } from 'node:crypto';

const tables = ['users', 'events', 'emoji_cache', 'settings', 'links',
  'state', 'feedback', 'fbmsgs', 'media_cache', 'rate'];
const localCli = fileURLToPath(new URL('../.local/cloud/node_modules/.bin/tgcloud', import.meta.url));
const cli = process.env.TGCLOUD_CLI ? resolve(process.env.TGCLOUD_CLI)
  : existsSync(localCli) ? localCli : 'tgcloud';

class ExportError extends Error {}

function query(project, sql) {
  // The CLI prints returned strings verbatim, but objects in JSON5. Wrapping
  // strict JSON in a marked string avoids eval, parsing logs and JSON5 deps.
  const source = `import { db } from 'sdk';
export default async function () {
  const rows = await db.all(${JSON.stringify(sql)});
  return 'DREL1:' + JSON.stringify(rows) + ':END';
}
`;
  writeFileSync(join(project, 'tgcloud/tasks/readSnapshot.js'), source, { mode: 0o600 });
  const result = spawnSync(cli, ['run', 'tasks/readSnapshot', '{}'], {
    cwd: project, encoding: 'utf8', timeout: 60_000, maxBuffer: 8 * 1024 * 1024,
    env: { TGCLOUD_TOKEN: process.env.TGCLOUD_TOKEN, PATH: process.env.PATH,
      HOME: project, NO_COLOR: '1', CI: '1' },
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  // Failure messages and stdout may include personal data. Never print them.
  if (result.error?.code === 'ENOENT') throw new ExportError('Не найден tgcloud. Задайте TGCLOUD_CLI с полным путём к программе.');
  if (result.status !== 0) throw new ExportError('Не удалось выполнить tgcloud run. Проверьте сеть, токен и наличие таблиц.');
  const match = result.stdout.trimEnd().match(/(?:^|\n)< DREL1:(\[.*\]):END(?:\s+\d+ms)?$/s);
  if (!match) throw new ExportError('Неполный ответ tgcloud run или неизвестный формат вывода.');
  const rows = JSON.parse(match[1]);
  if (!Array.isArray(rows)) throw new ExportError('Некорректный результат SQL.');
  return rows;
}

function manifest(project) {
  const sql = tables.map(t =>
    `SELECT '${t}' AS name, count(*) AS total, max(rowid) AS last_id FROM "${t}"`
  ).join(' UNION ALL ');
  const info = query(project, sql);
  if (info.length !== tables.length || info.some((r, i) =>
    r.name !== tables[i] || !Number.isSafeInteger(r.total) || r.total < 0 ||
    (r.total === 0 ? r.last_id !== null : !Number.isSafeInteger(r.last_id)))) {
    throw new ExportError('Не удалось проверить количество строк и границы таблиц.');
  }
  return info;
}

function dump(project, fd) {
  const write = record => writeFileSync(fd, JSON.stringify(record) + '\n');
  const before = manifest(project);
  write({ version: 1, counts: Object.fromEntries(before.map(r => [r.name, r.total])) });
  for (const { name, total, last_id } of before) {
    let count = 0, cursor = null, limit = 100;
    while (count < total) {
      // Only fixed table names and validated safe integers enter this query.
      // No keys, URLs or user IDs are passed in command line arguments.
      const where = cursor === null ? '' : `rowid > ${cursor} AND `;
      const sql = `SELECT rowid AS _cursor, * FROM "${name}" WHERE ${where}rowid <= ${last_id} ORDER BY rowid LIMIT ${limit}`;
      let rows;
      try {
        rows = query(project, sql);
      } catch (error) {
        if (limit === 1) throw error;
        limit = Math.max(1, Math.floor(limit / 2));
        continue;
      }
      if (!rows.length || rows.length > limit || count + rows.length > total) {
        throw new ExportError(`Изменилась таблица ${name}. Повторите экспорт при остановленной записи.`);
      }
      for (const row of rows) {
        if (!Number.isSafeInteger(row._cursor) || row._cursor > last_id ||
            (cursor !== null && row._cursor <= cursor) ||
            Object.values(row).some(v => typeof v !== 'string' && !Number.isSafeInteger(v))) {
          throw new ExportError(`Не удалось точно выгрузить значения в ${name}.`);
        }
        cursor = row._cursor;
        delete row._cursor;
      }
      write({ table: name, rows });
      count += rows.length;
    }
    if (cursor !== last_id) throw new ExportError(`Изменилась таблица ${name}. Повторите экспорт.`);
    console.log(`${name}: ${count}`);
  }
  if (JSON.stringify(manifest(project)) !== JSON.stringify(before)) {
    throw new ExportError('Во время выгрузки база изменилась. Остановите запись и повторите экспорт.');
  }
  write({ complete: true });
}

function main() {
  if (process.argv.length !== 3 || !process.env.TGCLOUD_TOKEN) {
    throw new ExportError('Нужны TGCLOUD_TOKEN в окружении и путь к новому файлу. Пример: node scripts/export.mjs .local/snapshot.ndjson');
  }
  process.umask(0o077);
  const target = resolve(process.argv[2]);
  if (existsSync(target)) throw new ExportError('Файл уже существует. Выберите другой путь.');
  mkdirSync(dirname(target), { recursive: true, mode: 0o700 });
  const project = mkdtempSync(join(tmpdir(), 'drel-read-'));
  const partial = join(dirname(target), `.${randomUUID()}.partial`);
  let fd;
  try {
    mkdirSync(join(project, '.tgcloud'));
    mkdirSync(join(project, 'tgcloud/tasks'), { recursive: true });
    fd = openSync(partial, 'wx', 0o600);
    dump(project, fd);
    fsyncSync(fd);
    closeSync(fd);
    fd = undefined;
    linkSync(partial, target); // atomic publication, never overwrite a file
  } finally {
    if (fd !== undefined) closeSync(fd);
    if (existsSync(partial)) unlinkSync(partial);
    rmSync(project, { recursive: true, force: true });
  }
}

try {
  main();
} catch (error) {
  console.error(error instanceof ExportError ? error.message : 'Экспорт прерван. Проверьте права, свободное место и доступность базы.');
  process.exitCode = 1;
}
