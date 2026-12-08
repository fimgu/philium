import test from 'node:test';
import assert from 'node:assert/strict';
import { githubIdentity } from './github.js';

test('githubIdentity reads https, scp and ssh remotes and rejects others', () => {
  assert.equal(githubIdentity('ssh://git@github.com/Org/One.git'), 'org/one');
  assert.equal(githubIdentity('git@github.com:org/one'), 'org/one');
  assert.equal(githubIdentity('https://github.com/org/one/'), 'org/one');
  assert.equal(githubIdentity('https://wrong.example/org/one'), null);
  assert.equal(githubIdentity('https://github.com/org/..'), null);
  assert.equal(githubIdentity(undefined), null);
});
