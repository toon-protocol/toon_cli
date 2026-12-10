import assert from 'node:assert/strict';
import { test } from 'node:test';
import { blockersInBody } from './ready-issues.ts';

test('blockersInBody parses the ## Blocked by heading form', () => {
  assert.deepEqual(blockersInBody('## Blocked by\n\n#12\n'), [12]);
  assert.deepEqual(blockersInBody('## Blocked by\n\n#12, #34\n\n## Other\n\n#56\n'), [12, 34]);
});

test('blockersInBody parses the documented Blocked by: #n fallback line', () => {
  assert.deepEqual(blockersInBody('Blocked by: #12\n\nSome body text.\n'), [12]);
  assert.deepEqual(blockersInBody('Blocked by: #12, #34\n\nSome body text.\n'), [12, 34]);
});

test('blockersInBody merges both forms and dedupes', () => {
  assert.deepEqual(blockersInBody('Blocked by: #12\n\n## Blocked by\n\n#12, #34\n'), [12, 34]);
});

test('blockersInBody ignores cross-repo references', () => {
  assert.deepEqual(blockersInBody('Blocked by: other/repo#99\n'), []);
  assert.deepEqual(blockersInBody('Blocked by: #12 and other/repo#99\n'), [12]);
});
