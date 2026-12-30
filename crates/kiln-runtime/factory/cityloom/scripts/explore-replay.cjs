#!/usr/bin/env node
// Replays one candidate bug: the exact driver actions of a bug, run twice, each time in a fresh browser, then checks that the
// observation the candidate names shows. FIXED and TRUSTED (read from the factory folder's read-only mount); the candidate is Kiln's
// own re-writing of what the model said, and every step goes through the driver's own `parseAction` again. Writes
// $OUT/replay.json ({runs: [{reproduced, error}, {reproduced, error}]}) and, when the second run reproduced it, $OUT/shot.png (a
// picture of the page after the steps: the bug's screenshot comes from here, never from the model).
//
// Environment: PORT (the app, on 127.0.0.1), OUT (folder, no trailing slash). Argument 2: the candidate as JSON.
'use strict';

const { parseAction, perform, initScript } = require('./explore-driver.cjs');

const norm = (s) => String(s).replace(/\s+/g, ' ').trim();
const clip = (s) => Array.from(norm(s)).slice(0, 200).join('');
const KINDS = ['console_error', 'visible_text', 'failed_request', 'missing_element'];

// The candidate as it was handed over, or {error}.
function readCandidate(text) {
  let c;
  try { c = JSON.parse(text); } catch (e) { return { error: 'the candidate is not JSON' }; }
  if (c === null || typeof c !== 'object' || !['en', 'fr-CA'].includes(c.language)) return { error: 'the candidate has no language' };
  if (!Array.isArray(c.steps) || c.steps.length === 0 || c.steps.length > 30) return { error: 'the candidate has no steps' };
  const steps = [];
  for (const step of c.steps) {
    const parsed = parseAction(JSON.stringify(step));
    if (parsed.error) return { error: `a step is refused: ${parsed.error}` };
    steps.push(parsed);
  }
  // Every observation is of a page: steps that never open one would be checked on a blank page, where an element is always missing.
  if (!steps.some((s) => s.action === 'goto')) return { error: 'the candidate never opens a page' };
  const o = c.observation;
  if (o === null || typeof o !== 'object' || !KINDS.includes(o.kind)) return { error: 'the candidate has no observation' };
  return { language: c.language, steps, observation: o };
}

// Whether the observation shows, after the steps.
async function shows(page, o, errors, responses) {
  switch (o.kind) {
    case 'console_error': return errors.some((e) => e.includes(norm(o.text)));
    case 'visible_text': {
      const text = await page.locator(o.selector).first().innerText({ timeout: 3000 }).catch(() => null);
      return text !== null && norm(text).includes(norm(o.text));
    }
    case 'failed_request':
      return responses.some((r) => r.method === String(o.method).toUpperCase() && r.path.toLowerCase() === String(o.path).split('?')[0].toLowerCase() && r.status === o.status);
    default:
      // An element that has not rendered yet is not a missing one: let the page settle first.
      await page.waitForLoadState('networkidle', { timeout: 5000 }).catch(() => {});
      return (await page.locator(o.selector).count()) === 0;
  }
}

// One replay in a browser of its own. Returns {reproduced, error}; takes the picture when asked and reproduced.
async function replayOnce(chromium, port, candidate, picture) {
  const browser = await chromium.launch({ args: ['--no-sandbox'] });
  try {
    const context = await browser.newContext({ locale: candidate.language });
    await context.addInitScript(initScript(candidate.language));
    const page = await context.newPage();
    const errors = [], responses = [];
    page.on('console', (m) => m.type() === 'error' && errors.push(norm(m.text())));
    page.on('pageerror', (e) => errors.push(norm(e.message)));
    page.on('response', (r) => responses.push({ method: r.request().method(), path: new URL(r.url()).pathname, status: r.status() }));
    const ctx = {
      origin: `http://127.0.0.1:${port}`,
      dir: process.env.OUT,
      onLanguage: async (lang) => {
        await context.setExtraHTTPHeaders({ 'Accept-Language': lang });
        await context.addInitScript(initScript(lang));
      },
    };
    for (const step of candidate.steps) {
      // A picture the candidate itself takes is not kept: the one that counts is taken below.
      const result = step.action === 'screenshot' ? { ok: true } : await perform(page, step, ctx);
      if (!result.ok) return { reproduced: false, error: clip(result.error || 'a step failed') };
    }
    const reproduced = await shows(page, candidate.observation, errors, responses);
    if (reproduced && picture) await page.screenshot({ path: `${process.env.OUT}/shot.png` });
    return { reproduced, error: null };
  } catch (e) {
    return { reproduced: false, error: clip(String(e.message ?? e).split('\n')[0]) };
  } finally {
    await browser.close().catch(() => {});
  }
}

async function main() {
  const fs = require('fs');
  const port = Number(process.env.PORT);
  const candidate = readCandidate(process.argv[2] ?? '');
  const out = process.env.OUT;
  if (!port || !out) throw new Error('PORT and OUT are required');
  if (candidate.error) {
    fs.writeFileSync(`${out}/replay.json`, JSON.stringify({ runs: [{ reproduced: false, error: candidate.error }, { reproduced: false, error: candidate.error }] }));
    return;
  }
  const { chromium } = require('playwright');
  const runs = [await replayOnce(chromium, port, candidate, false)];
  runs.push(await replayOnce(chromium, port, candidate, true));
  fs.writeFileSync(`${out}/replay.json`, JSON.stringify({ runs }));
}

if (require.main === module) main().catch((e) => { process.stderr.write(`${e.message}\n`); process.exit(1); });
module.exports = { readCandidate, shows };
