import assert from 'node:assert/strict';
import { test } from 'node:test';
import { mintAppToken } from './mint-app-token.ts';

test('a whitespace-only APP_PRIVATE_KEY falls back to the ambient GH_TOKEN', async () => {
  const saved = { ...process.env };
  process.env.APP_ID = '1';
  process.env.APP_PRIVATE_KEY = '   ';
  process.env.GH_TOKEN = 'ghs_ambient';
  try {
    assert.deepEqual(await mintAppToken(), { token: 'ghs_ambient', source: 'ambient' });
  } finally {
    process.env = saved;
  }
});
