#!/usr/bin/env node
// The explore station's only way to the app: one JSON action in (argv[2]), one JSON observation out (stdout). Trusted: Kiln puts
// it in the sandbox, the model never writes it. The browser is one Chromium that the first call starts and every call attaches to,
// so the page lives between calls; the turn count and the start time are kept in STATE_FILE, and the driver answers `stop` once
// a limit is reached. Mirrors `explore/driver.rs`: the same vocabulary, the same refusals; `explore-driver.test.cjs` pins it.
//
// Environment (set by Kiln, never by the model): EXPLORE_PORT (the app, on 127.0.0.1), EXPLORE_DIR (scratch folder for pictures
// and state), EXPLORE_MAX_TURNS, EXPLORE_MAX_MINUTES, EXPLORE_LANG (en or fr-CA).
'use strict';

const MAX_FIELD = 300;
const plain = (v) => typeof v === 'string' && v.length > 0 && [...v].length <= MAX_FIELD && !/\p{Cc}/u.test(v);

// The fields of each action, in the order Kiln documents them. Same vocabulary as `Action` in explore/driver.rs.
const FIELDS = {
  goto: ['path'], read_text: ['selector'], screenshot: ['name'], click: ['selector'], type: ['selector', 'text'],
  select: ['selector', 'value'], press: ['key'], wait_for: ['selector'], console: [], set_language: ['lang'],
};

// The action a line says, or {error}. Same rules as `parse_action` in explore/driver.rs.
function parseAction(line) {
  let value;
  try { value = JSON.parse(line); } catch (e) { return { error: 'the action is not JSON' }; }
  if (value === null || typeof value !== 'object' || Array.isArray(value)) return { error: 'the action must be a JSON object' };
  if (typeof value.action !== 'string' || !Object.prototype.hasOwnProperty.call(FIELDS, value.action)) {
    return { error: 'not an action the driver knows' };
  }
  const fields = FIELDS[value.action];
  const result = { action: value.action };
  for (const key of fields) {
    if (!plain(value[key])) return { error: `${key} must be a short plain text` };
    result[key] = value[key];
  }
  const extra = Object.keys(value).find((k) => k !== 'action' && !fields.includes(k));
  if (extra !== undefined) return { error: `${extra} is not a field of this action` };
  if (value.action === 'goto' && !(value.path.startsWith('/') && !value.path.startsWith('//') && !value.path.includes('\\'))) {
    return { error: 'goto takes a path of the app, starting with one /' };
  }
  if (value.action === 'screenshot' && !/^[A-Za-z0-9][A-Za-z0-9_-]{0,59}$/.test(value.name)) {
    return { error: "a picture's name is letters, digits, - and _" };
  }
  if (value.action === 'press' && !/^[A-Za-z0-9]{1,20}$/.test(value.key)) {
    return { error: 'a key is a name such as Enter or one letter or digit' };
  }
  if (value.action === 'set_language' && value.lang !== 'en' && value.lang !== 'fr-CA') return { error: 'a language is en or fr-CA' };
  return result;
}

// Why the session stops now, or null: the time limit first, since it also cuts a stuck action short.
function stopReason(turns, elapsedSecs, maxTurns, maxMinutes) {
  if (elapsedSecs >= maxMinutes * 60) return 'time limit';
  if (turns >= maxTurns) return 'turn limit';
  return null;
}

// The script every page of the browser runs before its own: it keeps what the page logs as errors (the browser outlives the driver's
// process, so the page itself holds them) and presents the language the session chose.
function initScript(lang) {
  const tag = JSON.stringify(lang);
  return `if (!window.__kilnErrors) { window.__kilnErrors = []; const log = console.error; console.error = (...a) => { window.__kilnErrors.push(a.map(String).join(' ').slice(0, 300)); log.apply(console, a); }; window.addEventListener('error', (e) => window.__kilnErrors.push(String(e.message).slice(0, 300))); Object.defineProperty(navigator, 'language', { get: () => ${tag} }); Object.defineProperty(navigator, 'languages', { get: () => [${tag}] }); }`;
}

// Does one parsed action on the page and returns what the driver prints. Shared with explore-replay.cjs, which runs a recorded list
// of actions in one process. `ctx`: origin (the app's, http://127.0.0.1:<port>), dir (where pictures go), onLanguage(lang).
async function perform(page, parsed, ctx) {
  switch (parsed.action) {
    case 'goto': {
      const response = await page.goto(`${ctx.origin}${parsed.path}`, { timeout: 15000 });
      return { ok: true, status: response ? response.status() : null, url: page.url().replace(ctx.origin, '') };
    }
    case 'read_text':
      return { ok: true, text: (await page.locator(parsed.selector).first().innerText({ timeout: 5000 })).slice(0, 4000) };
    case 'screenshot':
      await page.screenshot({ path: `${ctx.dir}/${parsed.name}.png` });
      return { ok: true, picture: `${parsed.name}.png` };
    case 'click':
      await page.locator(parsed.selector).first().click({ timeout: 5000 });
      return { ok: true, url: page.url().replace(ctx.origin, '') };
    case 'type':
      await page.locator(parsed.selector).first().fill(parsed.text, { timeout: 5000 });
      return { ok: true };
    case 'select':
      await page.locator(parsed.selector).first().selectOption(parsed.value, { timeout: 5000 });
      return { ok: true };
    case 'press':
      await page.keyboard.press(parsed.key);
      return { ok: true };
    case 'wait_for':
      await page.locator(parsed.selector).first().waitFor({ state: 'visible', timeout: 10000 });
      return { ok: true };
    case 'console':
      return { ok: true, errors: (await page.evaluate(() => window.__kilnErrors || [])).slice(-20) };
    case 'set_language':
      await ctx.onLanguage(parsed.lang);
      return { ok: true, lang: parsed.lang };
    default:
      return { ok: false, error: 'not an action the driver knows' };
  }
}

async function main() {
  const fs = require('fs');
  const env = process.env;
  const dir = env.EXPLORE_DIR, port = Number(env.EXPLORE_PORT);
  const maxTurns = Number(env.EXPLORE_MAX_TURNS), maxMinutes = Number(env.EXPLORE_MAX_MINUTES);
  const out = (o) => process.stdout.write(JSON.stringify(o) + '\n');
  if (!dir || !port || !maxTurns || !maxMinutes) return out({ ok: false, error: 'the driver is not set up' });
  const stateFile = `${dir}/state.json`;
  let state;
  try {
    state = fs.existsSync(stateFile) ? JSON.parse(fs.readFileSync(stateFile, 'utf8')) : { turns: 0, started: Date.now() };
    if (!Number.isFinite(state.turns) || !Number.isFinite(state.started)) throw new Error('bad state');
  } catch (e) {
    // Fail closed: a state that cannot be read ends the session. (The model's user owns this folder, so the limits here are a
    // courtesy to a cooperating model; the hard bounds are the station's timeout and token cap.)
    return out({ ok: false, stop: 'time limit' });
  }
  const stop = stopReason(state.turns, (Date.now() - state.started) / 1000, maxTurns, maxMinutes);
  if (stop) return out({ ok: false, stop });
  // Every call counts, a refused action too: a model cannot spend turns for free.
  state.turns += 1;
  fs.writeFileSync(stateFile, JSON.stringify(state));
  const parsed = parseAction(process.argv[2] ?? '');
  if (parsed.error) return out({ ok: false, error: parsed.error });
  const { chromium } = require('playwright');
  const cdp = `http://127.0.0.1:${env.EXPLORE_CDP_PORT || 9222}`;
  let browser;
  try { browser = await chromium.connectOverCDP(cdp); } catch (e) {
    // The first call: start Chromium (no network but the app's loopback is reachable in the sandbox anyway), then attach.
    const { spawn } = require('child_process');
    spawn(chromium.executablePath(), ['--headless=new', '--no-sandbox', `--remote-debugging-port=${env.EXPLORE_CDP_PORT || 9222}`, `--lang=${env.EXPLORE_LANG || 'en'}`], { detached: true, stdio: 'ignore' }).unref();
    for (let i = 0; i < 50 && !browser; i++) {
      await new Promise((r) => setTimeout(r, 200));
      try { browser = await chromium.connectOverCDP(cdp); } catch (e2) { /* not up yet */ }
    }
    if (!browser) return out({ ok: false, error: 'the browser did not start' });
  }
  const context = browser.contexts()[0] ?? (await browser.newContext({ locale: env.EXPLORE_LANG || 'en' }));
  const page = context.pages()[0] ?? (await context.newPage());
  // What the page logs as errors is kept in the page itself (the browser outlives this process), and the language the model chose
  // in the state file: both are set again on every call, harmlessly.
  const lang = state.lang || env.EXPLORE_LANG || 'en';
  await context.setExtraHTTPHeaders({ 'Accept-Language': lang });
  await context.addInitScript(initScript(lang));
  const origin = `http://127.0.0.1:${port}`;
  try {
    out(await perform(page, parsed, { origin, dir, onLanguage: (lang) => { state.lang = lang; fs.writeFileSync(stateFile, JSON.stringify(state)); } }));
  } catch (e) {
    out({ ok: false, error: String(e.message ?? e).split('\n')[0].slice(0, 300) });
  } finally {
    await browser.close().catch(() => {});
  }
}

if (require.main === module) main();
module.exports = { parseAction, stopReason, perform, initScript };
