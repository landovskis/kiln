'use strict';
const test = require('node:test');
const assert = require('node:assert');
const { parseAction, stopReason } = require('./explore-driver.cjs');

test('every action parses with exactly its fields', () => {
  assert.deepStrictEqual(parseAction('{"action":"click","selector":"button.go"}'), { action: 'click', selector: 'button.go' });
  assert.deepStrictEqual(parseAction('{"action":"type","selector":"#q","text":"Rue Laurier"}'), { action: 'type', selector: '#q', text: 'Rue Laurier' });
  assert.deepStrictEqual(parseAction('{"action":"select","selector":"#l","value":"fr"}'), { action: 'select', selector: '#l', value: 'fr' });
  assert.deepStrictEqual(parseAction('{"action":"press","key":"Enter"}'), { action: 'press', key: 'Enter' });
  assert.deepStrictEqual(parseAction('{"action":"wait_for","selector":".done"}'), { action: 'wait_for', selector: '.done' });
  assert.deepStrictEqual(parseAction('{"action":"console"}'), { action: 'console' });
  assert.deepStrictEqual(parseAction('{"action":"set_language","lang":"fr-CA"}'), { action: 'set_language', lang: 'fr-CA' });
  assert.deepStrictEqual(parseAction('{"action":"goto","path":"/maps.html?x=1"}'), { action: 'goto', path: '/maps.html?x=1' });
  assert.deepStrictEqual(parseAction('{"action":"read_text","selector":"#map h1"}'), { action: 'read_text', selector: '#map h1' });
  assert.deepStrictEqual(parseAction('{"action":"screenshot","name":"step-2"}'), { action: 'screenshot', name: 'step-2' });
});

test('the driver refuses an action outside its vocabulary', () => {
  for (const line of ['{"action":"eval","code":"1"}', '{"action":"GOTO","path":"/"}', '{"action":"hover","selector":"a"}', '{"action":"Click","selector":"a"}', '{"action":""}',
    '{"path":"/"}', '{"action":7}', '["goto","/"]', '"goto"', 'goto /', '', '{"action":"toString"}', '{"action":"__proto__"}']) {
    assert.ok(parseAction(line).error, line);
  }
});

test('goto reaches only the apps own pages', () => {
  for (const path of ['https://example.com/', 'http://127.0.0.1:1/', '//evil.test/x', 'file:///etc/passwd', 'maps.html', 'javascript:alert(1)', '/a\\b', '']) {
    assert.ok(parseAction(JSON.stringify({ action: 'goto', path })).error, path);
  }
});

test('a missing, wrong, extra or unreasonable field is refused', () => {
  for (const line of ['{"action":"goto"}', '{"action":"goto","path":5}', '{"action":"goto","path":"/","wait":1}', '{"action":"read_text","selector":""}',
    '{"action":"read_text","selector":"a\\nb"}', '{"action":"screenshot","name":"../x"}', '{"action":"screenshot","name":"a.png"}', '{"action":"screenshot","name":"-a"}']) {
    assert.ok(parseAction(line).error, line);
  }
  for (const control of ['\u0085', '\u007f', '\u0000']) assert.ok(parseAction(JSON.stringify({ action: 'read_text', selector: `a${control}b` })).error, control);
  assert.ok(!parseAction(JSON.stringify({ action: 'read_text', selector: '\u{1F600}'.repeat(300) })).error, 'characters, not bytes');
  assert.ok(parseAction(JSON.stringify({ action: 'read_text', selector: 'a'.repeat(301) })).error);
  assert.ok(!parseAction(JSON.stringify({ action: 'read_text', selector: 'a'.repeat(300) })).error);
});

test('the new actions refuse what is missing, extra or outside their values', () => {
  for (const line of ['{"action":"click"}', '{"action":"type","selector":"#q"}', '{"action":"type","selector":"#q","text":""}', '{"action":"select","selector":"#q"}',
    '{"action":"press","key":"Control+a"}', '{"action":"press","key":""}', '{"action":"press","key":"a","extra":1}', '{"action":"console","limit":5}',
    '{"action":"set_language","lang":"de"}', '{"action":"set_language","lang":"EN"}', '{"action":"set_language"}', '{"action":"wait_for","selector":"a\\nb"}']) {
    assert.ok(parseAction(line).error, line);
  }
});

test('the limits stop the session, the time limit first', () => {
  assert.strictEqual(stopReason(59, 30 * 60 - 1, 60, 30), null);
  assert.strictEqual(stopReason(60, 5, 60, 30), 'turn limit');
  assert.strictEqual(stopReason(1, 30 * 60, 60, 30), 'time limit');
  assert.strictEqual(stopReason(60, 30 * 60, 60, 30), 'time limit');
});

const { spawnSync } = require('node:child_process');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');

// The driver as a process, without a browser: the paths that answer before Chromium is touched.
function drive(action, state, extra = {}) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'explore-'));
  if (state !== undefined) fs.writeFileSync(path.join(dir, 'state.json'), state);
  const env = { PATH: process.env.PATH, EXPLORE_DIR: dir, EXPLORE_PORT: '8080', EXPLORE_MAX_TURNS: '3', EXPLORE_MAX_MINUTES: '30', ...extra };
  const run = spawnSync(process.execPath, [path.join(__dirname, 'explore-driver.cjs'), action], { env, encoding: 'utf8' });
  let saved = null;
  try { saved = JSON.parse(fs.readFileSync(path.join(dir, 'state.json'), 'utf8')); } catch (e) { /* none, or the bad one the test wrote */ }
  return { out: JSON.parse(run.stdout), saved };
}

test('a driver that is not set up says so', () => {
  assert.deepStrictEqual(drive('{"action":"goto","path":"/"}', undefined, { EXPLORE_MAX_TURNS: '' }).out, { ok: false, error: 'the driver is not set up' });
});

test('an action outside the vocabulary is refused and still counts as a turn', () => {
  const { out, saved } = drive('{"action":"eval"}', JSON.stringify({ turns: 1, started: Date.now() }));
  assert.strictEqual(out.ok, false);
  assert.ok(out.error);
  assert.strictEqual(saved.turns, 2);
});

test('the call after the last turn answers stop and counts nothing', () => {
  const { out, saved } = drive('{"action":"goto","path":"/"}', JSON.stringify({ turns: 3, started: Date.now() }));
  assert.deepStrictEqual(out, { ok: false, stop: 'turn limit' });
  assert.strictEqual(saved.turns, 3);
});

test('a session older than its minutes answers stop, and a state that cannot be read ends the session', () => {
  assert.deepStrictEqual(drive('{"action":"goto","path":"/"}', JSON.stringify({ turns: 0, started: Date.now() - 31 * 60 * 1000 })).out, { ok: false, stop: 'time limit' });
  for (const state of ['{not json', '{"turns":"x","started":1}', 'null']) {
    assert.deepStrictEqual(drive('{"action":"goto","path":"/"}', state).out, { ok: false, stop: 'time limit' }, state);
  }
});
