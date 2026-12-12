import assert from 'node:assert/strict';
import { test } from 'node:test';

// Set before importing so the module does not shell out to `gh repo view`.
process.env.GITHUB_REPOSITORY = 'toon-protocol/toon_cli';
const { blockersInBody } = await import('./ready-issues.ts');

const body = (lines: string) => `## Blocked by\n${lines}\n`;

test('a bare #N blocker is parsed', () => {
  assert.deepEqual(blockersInBody(body('- #12')), [12]);
});

test('a plain issue URL blocker is parsed', () => {
  assert.deepEqual(
    blockersInBody(body('- https://github.com/toon-protocol/toon_cli/issues/12')),
    [12],
  );
});

test('an owner/repo#N blocker is parsed', () => {
  assert.deepEqual(blockersInBody(body('- toon-protocol/toon_cli#12')), [12]);
});

test('a markdown link to the issue URL is parsed', () => {
  assert.deepEqual(
    blockersInBody(body('- [blocker](https://github.com/toon-protocol/toon_cli/issues/12)')),
    [12],
  );
});

test('owner/repo matching is case-insensitive', () => {
  assert.deepEqual(
    blockersInBody(
      body('- TOON-Protocol/Toon_Cli#7\n- https://github.com/TOON-PROTOCOL/TOON_CLI/issues/8'),
    ),
    [7, 8],
  );
});

test("another repository's URL or qualified reference does not block", () => {
  assert.deepEqual(blockersInBody(body('- https://github.com/other/repo/issues/12')), []);
  assert.deepEqual(blockersInBody(body('- other/repo#12')), []);
  assert.deepEqual(blockersInBody(body('- xtoon-protocol/toon_cli#12')), []);
});

test('references outside the Blocked by section are ignored', () => {
  assert.deepEqual(
    blockersInBody('## Blocked by\nNone\n\n## Notes\n#12 https://github.com/toon-protocol/toon_cli/issues/13\n'),
    [],
  );
});

test('mixed forms keep text order and duplicates collapse', () => {
  assert.deepEqual(
    blockersInBody(
      body('- https://github.com/toon-protocol/toon_cli/issues/9\n- #3\n- toon-protocol/toon_cli#9'),
    ),
    [9, 3],
  );
});

test('no Blocked by heading means no listed blockers', () => {
  assert.deepEqual(blockersInBody('Just #12 in prose.\n'), []);
});
