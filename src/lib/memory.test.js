import test from 'node:test';
import assert from 'node:assert/strict';
import { relTime, memoryAuthor } from './memory.js';

test('relTime reads naturally', () => {
  const now = 1_000_000_000_000;
  assert.equal(relTime(now, now), 'just now');
  assert.equal(relTime(now - 5_000, now), '5 seconds ago');
  assert.equal(relTime(now - 60_000, now), '1 minute ago');
  assert.equal(relTime(now - 3 * 86_400_000, now), '3 days ago');
  assert.equal(relTime(now - 400 * 86_400_000, now), '1 year ago');
  assert.equal(relTime(now + 10_000, now), 'just now');
});

test('memoryAuthor names who saved a note', () => {
  assert.equal(memoryAuthor({ source: 'you', author: 'x' }), 'you');
  assert.equal(memoryAuthor({ source: 'agent', author: 'Ada' }), 'Ada');
  assert.equal(memoryAuthor({ source: 'agent' }), 'an agent');
});
