'use strict';
const test = require('node:test');
const assert = require('node:assert');
const { readCandidate, shows } = require('./explore-replay.cjs');

const good = {
  language: 'fr-CA',
  steps: [{ action: 'set_language', lang: 'fr-CA' }, { action: 'goto', path: '/maps.html' }, { action: 'console' }],
  observation: { kind: 'console_error', text: 'TypeError: x' },
};

test('a candidate is read with its steps parsed by the driver again', () => {
  const c = readCandidate(JSON.stringify(good));
  assert.strictEqual(c.error, undefined);
  assert.deepStrictEqual(c.steps[1], { action: 'goto', path: '/maps.html' });
  assert.strictEqual(c.language, 'fr-CA');
});

test('a step outside the vocabulary, an address, no steps, too many, a bad language or kind is refused', () => {
  const bad = [
    { ...good, steps: [{ action: 'eval', code: '1' }] },
    { ...good, steps: [{ action: 'goto', path: 'https://example.com/' }] },
    { ...good, steps: [] },
    { ...good, steps: [{ action: 'console' }], observation: { kind: 'missing_element', selector: 'h1' } },
    { ...good, steps: Array(31).fill({ action: 'console' }) },
    { ...good, language: 'de' },
    { ...good, observation: { kind: 'vibes' } },
    { ...good, observation: null },
  ];
  for (const c of bad) assert.ok(readCandidate(JSON.stringify(c)).error, JSON.stringify(c).slice(0, 80));
  assert.ok(readCandidate('not json').error);
  assert.ok(readCandidate('null').error);
});

function page({ text = null, count = 0 } = {}) {
  return { waitForLoadState: async () => {}, locator: () => ({ first: () => ({ innerText: async () => { if (text === null) throw new Error('none'); return text; } }), count: async () => count }) };
}

test('each kind of observation shows only when it is there', async () => {
  const errors = ['Uncaught TypeError: x is undefined'];
  const responses = [{ method: 'GET', path: '/API/tiles', status: 500 }];
  assert.ok(await shows(page(), { kind: 'console_error', text: 'TypeError:  x is undefined' }, errors, responses));
  assert.ok(!(await shows(page(), { kind: 'console_error', text: 'RangeError' }, errors, responses)));
  assert.ok(await shows(page({ text: 'Total:\n NaN' }), { kind: 'visible_text', selector: 'body', text: 'Total: NaN' }, [], []));
  assert.ok(!(await shows(page({ text: 'Total: 3' }), { kind: 'visible_text', selector: 'body', text: 'NaN' }, [], [])));
  assert.ok(!(await shows(page(), { kind: 'visible_text', selector: 'body', text: 'NaN' }, [], [])), 'an element that is not there shows nothing');
  assert.ok(await shows(page(), { kind: 'failed_request', method: 'get', path: '/api/tiles?x=1', status: 500 }, [], responses));
  assert.ok(!(await shows(page(), { kind: 'failed_request', method: 'POST', path: '/api/tiles', status: 500 }, [], responses)));
  assert.ok(!(await shows(page(), { kind: 'failed_request', method: 'GET', path: '/api/tiles', status: 404 }, [], responses)));
  assert.ok(await shows(page({ count: 0 }), { kind: 'missing_element', selector: 'h1' }, [], []));
  assert.ok(!(await shows(page({ count: 1 }), { kind: 'missing_element', selector: 'h1' }, [], [])));
});
