import assert from 'node:assert/strict';
import { test } from 'node:test';
import { blockersInBody, stripCode } from './ready-issues.ts';

// Mirrors the spec check in reasonToSkip, which runs on the stripped body.
const SPEC_RE = /^##\s+User Stories\s*$/im;

test('a Blocked by heading quoted in a fence is not a blocker (issue #81)', () => {
  assert.deepEqual(
    blockersInBody('Quoting the template:\n```md\n## Blocked by\n- #123\n```\n'),
    [],
  );
});

test('a User Stories heading quoted in a fence is not a spec (issue #81)', () => {
  assert.equal(
    SPEC_RE.test(stripCode('Example spec shape:\n```\n## User Stories\n- As a user...\n```\n')),
    false,
  );
});

test('an inline-code issue number under Blocked by is not a blocker (issue #81)', () => {
  assert.deepEqual(
    blockersInBody('## Blocked by\n\nMentioned `#123` in passing, not a blocker.\n'),
    [],
  );
});

test('a real Blocked by heading outside a fence still blocks', () => {
  assert.deepEqual(blockersInBody('## Blocked by\n\n- #123\n'), [123]);
});

test('a real User Stories heading outside a fence is still a spec', () => {
  assert.equal(SPEC_RE.test(stripCode('## User Stories\n\n- As a user...\n')), true);
});

test('tilde fences are blanked too', () => {
  assert.deepEqual(blockersInBody('~~~\n## Blocked by\n- #123\n~~~\n'), []);
});

test('a real heading after a closed fence still counts', () => {
  assert.deepEqual(
    blockersInBody('```\n## Blocked by\n- #999\n```\n\n## Blocked by\n\n- #123\n'),
    [123],
  );
});
