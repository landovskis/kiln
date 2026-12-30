// The crawler of explore-crawl.sh: trusted, run by node in the sandbox. Environment: PORT, OUT (the file to write), PAGES (the
// pages, space separated paths). For each page and each of the languages en and fr-CA it loads the page cold and notes what
// is wrong; it follows no link off the app's own origin. It writes JSON that Kiln's strict parser reads (explore/crawl.rs).
'use strict';

const LANGS = ['en', 'fr-CA'];
// Kept longer than Kiln keeps it (300): Kiln scans the whole text for a secret before it cuts.
const MAX_TEXT = 1000;
const MAX_PAGES = 100;
const clip = (s) => Array.from(String(s).replace(/\s+/g, ' ').trim()).slice(0, MAX_TEXT).join('');
// What a page shows when it broke: text a person would call a bug.
const BROKEN_TEXT = /\b(undefined|NaN|\[object Object\]|Traceback|panicked at)\b/;

async function main() {
  const { chromium } = require('playwright');
  const port = Number(process.env.PORT);
  const origin = `http://127.0.0.1:${port}`;
  const pages = (process.env.PAGES || '').split(/\s+/).filter((p) => /^\/[A-Za-z0-9._-]+\.html$/.test(p)).slice(0, MAX_PAGES);
  const browser = await chromium.launch({ args: ['--no-sandbox'] });
  const result = { pages: [], observations: [] };
  const see = (page, lang, observation) => result.observations.push({ page, lang, ...observation });
  for (const path of pages) {
    for (const lang of LANGS) {
      const context = await browser.newContext({ locale: lang });
      const tab = await context.newPage();
      tab.on('console', (m) => m.type() === 'error' && see(path, lang, { kind: 'console_error', text: clip(m.text()) }));
      tab.on('pageerror', (e) => see(path, lang, { kind: 'console_error', text: clip(e.message) }));
      tab.on('response', (r) => {
        if (r.status() >= 400) see(path, lang, { kind: 'failed_request', method: r.request().method(), path: new URL(r.url()).pathname, status: r.status() });
      });
      try {
        const response = await tab.goto(origin + path, { timeout: 20000, waitUntil: 'networkidle' });
        if (lang === LANGS[0]) result.pages.push({ path, status: response ? response.status() : 0 });
        if ((await tab.locator('h1, main').count()) === 0) see(path, lang, { kind: 'missing_element', selector: 'h1, main' });
        if ((await tab.locator('img:not([alt])').count()) > 0) see(path, lang, { kind: 'missing_element', selector: 'img[alt]' });
        const body = await tab.locator('body').innerText({ timeout: 5000 });
        const broken = BROKEN_TEXT.exec(body);
        if (broken) see(path, lang, { kind: 'visible_text', selector: 'body', text: clip(broken[0]) });
        // Links to the app's own pages that do not answer.
        for (const href of await tab.locator('a[href^="/"]').evaluateAll((as) => as.map((a) => a.getAttribute('href')))) {
          const target = href.split(/[?#]/)[0];
          if (!/^\/[A-Za-z0-9._\/-]*$/.test(target) || target.startsWith('//')) continue;
          const answer = await context.request.get(origin + target, { timeout: 10000 }).catch(() => null);
          if (!answer || answer.status() >= 400) see(path, lang, { kind: 'failed_request', method: 'GET', path: target, status: answer ? answer.status() : 0 });
        }
      } catch (e) {
        see(path, lang, { kind: 'console_error', text: clip(`the page did not load: ${e.message.split('\n')[0]}`) });
        if (lang === LANGS[0]) result.pages.push({ path, status: 0 });
      }
      await context.close();
    }
  }
  await browser.close();
  require('fs').writeFileSync(process.env.OUT, JSON.stringify(result));
}

if (require.main === module) main().catch((e) => { console.error(e.message); process.exit(1); });
