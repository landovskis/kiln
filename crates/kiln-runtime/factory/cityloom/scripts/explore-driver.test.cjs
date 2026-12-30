'use strict';
const test = require('node:test');
const assert = require('node:assert');
const { parseAction, stopReason } = require('./explore-driver.cjs');

test('the three actions parse with exactly their fields', () => {
  assert.deepStrictEqual(parseAction('{"action":"goto","path":"/maps.html?x=1"}'), { action: 'goto', path: '/maps.html?x=1' });
  assert.deepStrictEqual(parseAction('{"action":"read_text","selector":"#map h1"}'), { action: 'read_text', selector: '#map h1' });
  assert.deepStrictEqual(parseAction('{"action":"screenshot","name":"step-2"}'), { action: 'screenshot', name: 'step-2' });
});

test('the driver refuses an action outside its vocabulary', () => {
  for (const line of ['{"action":"eval","code":"1"}', '{"action":"GOTO","path":"/"}', '{"action":"click","selector":"a"}', '{"action":""}',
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
  assert.ok(parseAction(JSON.stringify({ action: 'read_text', selector: 'a'.repeat(301) })).error);
  assert.ok(!parseAction(JSON.stringify({ action: 'read_text', selector: 'a'.repeat(300) })).error);
});

test('the limits stop the session, the time limit first', () => {
  assert.strictEqual(stopReason(59, 30 * 60 - 1, 60, 30), null);
  assert.strictEqual(stopReason(60, 5, 60, 30), 'turn limit');
  assert.strictEqual(stopReason(1, 30 * 60, 60, 30), 'time limit');
  assert.strictEqual(stopReason(60, 30 * 60, 60, 30), 'time limit');
});
