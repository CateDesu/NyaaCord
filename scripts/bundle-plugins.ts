// Bundle the desktop plugins for scripts/dev.ps1.
import { spawnSync } from 'node:child_process';
import { existsSync, mkdirSync, readdirSync, readFileSync, writeFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';

const root = fileURLToPath(new URL('../', import.meta.url));
const out = fileURLToPath(new URL('../target/plugins/', import.meta.url));
mkdirSync(out, { recursive: true });
const esbuild = process.env.ESBUILD ?? 'esbuild';
interface Listed {
  name: string;
  description: string;
  warning?: string;
}

const index: Listed[] = [];
for (const name of readdirSync(`${root}plugins`).sort()) {
  const entry = `${root}plugins/${name}/src/index.ts`;
  if (!existsSync(entry)) continue;
  const lines = readFileSync(entry, 'utf8').split(/\r?\n/);
  const header = lines.slice(0, Math.max(0, lines.findIndex((l) => !l.startsWith('// @')))).join('\n');
  const r = spawnSync(esbuild, [entry, '--bundle', '--format=iife', '--target=es2023', '--log-level=warning', `--banner:js=${header}`, `--outfile=${out}${name}.js`],
    { stdio: 'inherit' });
  if (r.status !== 0) process.exit(r.status ?? 1);
  const warning = header.match(/^\/\/ @warning (.*)$/m)?.[1] ?? '';
  index.push({
    name,
    description: header.match(/^\/\/ @description (.*)$/m)?.[1] ?? '',
    ...(warning ? { warning } : {}),
  });
}
writeFileSync(`${out}index.json`, JSON.stringify(index, null, 2) + '\n');
