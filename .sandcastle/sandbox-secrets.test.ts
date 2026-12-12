import assert from 'node:assert/strict';
import { test } from 'node:test';
import { sandboxSecrets } from './sandbox-secrets.ts';

test('a whitespace-only secret is omitted, not forwarded blank', () => {
  const saved = { ...process.env };
  process.env.CLAUDE_CODE_OAUTH_TOKEN = '   ';
  process.env.GH_TOKEN = '\t';
  try {
    assert.deepEqual(sandboxSecrets(), {});
  } finally {
    process.env = saved;
  }
});

test('a set secret is forwarded trimmed', () => {
  const saved = { ...process.env };
  process.env.CLAUDE_CODE_OAUTH_TOKEN = '  tok  ';
  delete process.env.GH_TOKEN;
  try {
    assert.deepEqual(sandboxSecrets(), { CLAUDE_CODE_OAUTH_TOKEN: 'tok' });
  } finally {
    process.env = saved;
  }
});
