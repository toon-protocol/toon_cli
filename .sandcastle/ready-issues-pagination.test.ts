import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { mkdtempSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

const HERE = fileURLToPath(new URL('.', import.meta.url));
const TSX = join(HERE, 'node_modules', '.bin', 'tsx');
const SCRIPT = join(HERE, 'ready-issues.ts');

// A stub `gh` answering from a scenario JSON file. The candidate list is
// paginated at `scenario.pageSize` issues per page (the real API pages at
// 100; the small page size keeps the fixture short while still exercising
// the follow-the-cursor loop). A cursor is the index of the next page.
const STUB_GH = `#!/usr/bin/env node
import { readFileSync } from 'node:fs';
const scenario = JSON.parse(readFileSync(process.env.STUB_SCENARIO, 'utf8'));
const args = process.argv.slice(2);
const fail = (status, stderr) => { process.stderr.write(stderr); process.exit(status); };
const PAGE = scenario.pageSize ?? 100;
if (args[0] === 'api' && args[1] === 'graphql') {
  const query = args.find((a) => a.startsWith('query=')) ?? '';
  if (query.includes('issues(')) {
    const after = args.find((a) => a.startsWith('after='))?.slice(6);
    const start = after === undefined ? 0 : Number(after.split('-').pop());
    const nodes = scenario.list.slice(start, start + PAGE).map((number) => ({ number }));
    const hasNextPage = start + PAGE < scenario.list.length;
    process.stdout.write(JSON.stringify({
      nodes,
      pageInfo: { hasNextPage, endCursor: hasNextPage ? 'page-' + (start + PAGE) : null },
    }));
    process.exit(0);
  }
  const num = Number(args.find((a) => a.startsWith('num='))?.slice(4));
  process.stdout.write(JSON.stringify({
    number: num,
    state: 'OPEN',
    body: '',
    labels: { nodes: [{ name: 'ready-for-agent' }] },
    subIssues: { totalCount: 0 },
    blockedBy: { nodes: [] },
  }));
  process.exit(0);
}
if (args[0] === 'pr' && args[1] === 'list') { process.stdout.write('[]'); process.exit(0); }
fail(1, 'stub gh: unhandled args ' + JSON.stringify(args) + '\\n');
`;

function runReady(scenario: unknown): { status: number | null; stdout: string; stderr: string } {
  const dir = mkdtempSync(join(tmpdir(), 'ready-issues-pagination-'));
  writeFileSync(join(dir, 'gh'), STUB_GH, { mode: 0o755 });
  const scenarioFile = join(dir, 'scenario.json');
  writeFileSync(scenarioFile, JSON.stringify(scenario));
  const res = spawnSync(TSX, [SCRIPT], {
    encoding: 'utf8',
    env: {
      ...process.env,
      PATH: `${dir}:${process.env.PATH}`,
      STUB_SCENARIO: scenarioFile,
      GITHUB_REPOSITORY: 'toon-protocol/toon_cli',
    },
  });
  return { status: res.status, stdout: res.stdout, stderr: res.stderr };
}

test('a ready issue past the first candidate page is still selected', () => {
  const res = runReady({ pageSize: 2, list: [201, 202, 203] });
  assert.equal(res.status, 0, res.stderr);
  assert.equal(res.stdout.trim(), '[201,202,203]');
  assert.match(res.stderr, /#203: ready/);
});

test('an empty candidate list selects nothing', () => {
  const res = runReady({ pageSize: 2, list: [] });
  assert.equal(res.status, 0, res.stderr);
  assert.equal(res.stdout.trim(), '[]');
});
