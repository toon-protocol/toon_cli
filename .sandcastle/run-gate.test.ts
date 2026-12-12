import assert from 'node:assert/strict';
import { test } from 'node:test';
import { spawnSync } from 'node:child_process';
import { gateFromCi, stepScript } from './run-gate.ts';

const CI = `
name: CI
on: [push, pull_request]
jobs:
  docs:
    runs-on: ubuntu-latest
    steps:
      - run: echo not the gate
  gate:
    name: Format, test and lint
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - uses: actions/setup-node@v4
      - name: Install
        run: npm ci
      - run: |
          npm run lint
          npm test
      - name: Only on main
        if: github.ref == 'refs/heads/main'
        run: npm run deploy-check
      - name: Needs a GitHub expression
        run: echo \${{ github.sha }}
      - name: In a folder, with env
        working-directory: web
        env:
          CI: 'true'
          NAME: it's
        run: npm run build
`;

test('a gate job in ci.yml becomes the gate: its run steps, in order', () => {
  const { steps } = gateFromCi(CI);
  assert.deepEqual(
    steps.map((s) => s.command),
    [
      'npm ci',
      'npm run lint\nnpm test',
      "cd 'web'\nexport CI='true' NAME='it'\\''s'\nnpm run build",
    ]
  );
  assert.equal(steps[0]!.name, 'Install');
});

test('steps that cannot be run faithfully are skipped, and the notes say which', () => {
  const { notes } = gateFromCi(CI);
  const text = notes.join('\n');
  assert.match(text, /Only on main/);
  assert.match(text, /Needs a GitHub expression/);
  assert.doesNotMatch(text, /actions\/checkout/);
});

test('a job called checks is the gate when there is no gate job', () => {
  const { steps } = gateFromCi('jobs:\n  checks:\n    steps:\n      - run: make check\n');
  assert.deepEqual(
    steps.map((s) => s.command),
    ['make check']
  );
});

test('no ci.yml: the gate runs nothing, and says so', () => {
  const { steps, notes } = gateFromCi(null);
  assert.deepEqual(steps, []);
  assert.match(notes.join('\n'), /no \.github\/workflows\/ci\.yml/i);
  assert.match(notes.join('\n'), /nothing/i);
});

test('a ci.yml with no gate job runs nothing, and says why', () => {
  const { steps, notes } = gateFromCi('jobs:\n  lint:\n    steps:\n      - run: x\n');
  assert.deepEqual(steps, []);
  assert.match(notes.join('\n'), /no `gate` or `checks` job/);
});

test('a gate job with no runnable step runs nothing, and says so', () => {
  const { steps, notes } = gateFromCi(
    'jobs:\n  gate:\n    steps:\n      - uses: actions/checkout@v4\n'
  );
  assert.deepEqual(steps, []);
  assert.match(notes.join('\n'), /no runnable step/);
});

test('a ci.yml that is not valid YAML is an error, not a silent empty gate', () => {
  assert.throws(() => gateFromCi('jobs: [unclosed'));
});

test('a GitHub expression in env or working-directory skips the step too', () => {
  const { steps, notes } = gateFromCi(
    'jobs:\n  gate:\n    steps:\n      - name: Secretive\n        env:\n          T: ${{ secrets.T }}\n        run: make\n'
  );
  assert.deepEqual(steps, []);
  assert.match(notes.join('\n'), /Secretive/);
});

test('the expression note names the expression syntax literally', () => {
  const { notes } = gateFromCi('jobs:\n  gate:\n    steps:\n      - run: echo ${{ x }}\n');
  assert.match(notes.join('\n'), /a \$\{\{ \}\} expression/);
});

// The sandbox runs a step with `sh`, which in the image is dash.
const asTheSandboxRuns = (command: string) =>
  spawnSync('sh', ['-c', stepScript(command)], { encoding: 'utf8' });

test('a step runs under sh, which has no pipefail of its own', () => {
  const run = asTheSandboxRuns(`echo "it's" 'a "step"'`);
  assert.equal(run.status, 0, run.stderr);
  assert.equal(run.stdout, `it's a "step"\n`);
});

test('a step fails when a command inside a pipeline fails', () => {
  assert.notEqual(asTheSandboxRuns('false | cat').status, 0);
});

test('a step stops at its first failing line', () => {
  const run = asTheSandboxRuns('false\necho reached');
  assert.notEqual(run.status, 0);
  assert.equal(run.stdout, '');
});

test('a step with a non-bash shell is skipped with a note, a bash step still runs', () => {
  const { steps, notes } = gateFromCi(
    'jobs:\n  gate:\n    steps:\n' +
      '      - name: Python step\n        shell: python\n        run: print(1)\n' +
      '      - name: Sh step\n        shell: sh\n        run: echo hi\n' +
      '      - name: Bash step\n        shell: bash\n        run: echo hi\n' +
      '      - name: Default step\n        run: echo bye\n'
  );
  assert.deepEqual(
    steps.map((s) => s.name),
    ['Bash step', 'Default step']
  );
  const text = notes.join('\n');
  assert.match(text, /Python step.*shell: python/);
  assert.match(text, /Sh step.*shell: sh/);
});

test('a multi-line step with a missing working-directory fails and runs none of its lines', () => {
  const { steps } = gateFromCi(
    'jobs:\n  gate:\n    steps:\n      - working-directory: no-such-dir\n        run: |\n          echo first-line\n          echo second-line\n'
  );
  assert.equal(steps.length, 1);
  const run = asTheSandboxRuns(steps[0]!.command);
  assert.notEqual(run.status, 0);
  assert.doesNotMatch(run.stdout, /first-line|second-line/);
});
