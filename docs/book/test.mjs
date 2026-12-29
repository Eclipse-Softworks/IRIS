import assert from 'node:assert/strict';
import { readFileSync, mkdtempSync, writeFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { spawnSync } from 'node:child_process';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { launch } from './browser.mjs';
import { chapters } from './render.mjs';

process.chdir(fileURLToPath(new URL('.', import.meta.url)));
const articles=chapters(readFileSync('../BOOK.md','utf8'));
const blocks=articles.flatMap(a=>a.tokens.filter(t=>t.type==='fence'));
const browser=await launch();
try {
  const page=await browser.newPage({viewport:{width:1440,height:900}});
  const errors=[];
  page.on('pageerror',e=>errors.push(e.message));
  page.on('request',r=>{ if (/^https?:/.test(r.url())) errors.push(r.url()) });
  const url=pathToFileURL(resolve('../The-IRIS-Programming-Language.html')).href;
  await page.goto(url);
  await page.evaluate(()=>document.fonts.ready);
  assert.equal(await page.locator('article').count(),articles.length);
  const code=await page.locator('pre code').allTextContents();
  assert.deepEqual(code,blocks.map(b=>b.content.replace(/\n$/,'')));
  // Exercise the copy action without replacing the developer's clipboard.
  await page.evaluate(()=>Object.defineProperty(navigator, 'clipboard', {
    value: {writeText: async value=>{window.copiedCode=value}}
  }));
  await page.locator('article.active [data-copy]').first().click();
  assert.equal(await page.evaluate(()=>window.copiedCode),code[0]);
  await page.locator('article.active [data-wrap]').first().click();
  assert.equal(await page.locator('article.active .snippet.wrap').count(),1);
  await page.locator('#sections a').nth(1).click();
  await page.waitForURL(url+'#12-installation-and-toolchain-health');
  await page.keyboard.press('/');
  await page.locator('dialog input').fill('test_pages_lay_out');
  await page.keyboard.press('Enter');
  await page.waitForSelector('article.active[id^="chapter-19-"]');
  await page.click('#theme');
  await page.click('#size');
  await page.reload();
  await page.waitForSelector('html[data-dark] article.active[id^="chapter-19-"]');
  assert.equal(await page.locator('article.active').evaluate(e=>getComputedStyle(e).fontSize),'18px');
  await page.setViewportSize({width:390,height:844});
  await page.click('#menu');
  await page.click('#chapters a[href^="#chapter-8-"]');
  await page.waitForSelector('article.active[id^="chapter-8-"]');
  assert.ok(!await page.locator('#chapters').isVisible());
  for (const width of [320,390,768,1024,1280,1440]) {
    await page.setViewportSize({width,height:820});
    const issues=await page.evaluate(()=>{
      const all=[...document.querySelectorAll('article')];
      const selected=document.querySelector('.active');
      const bad=[];
      for (const a of all) {
        a.classList.add('active');
        if (document.documentElement.scrollWidth>innerWidth) bad.push(a.id);
        a.classList.remove('active');
      }
      selected.classList.add('active');
      return bad;
    });
    assert.deepEqual(issues,[],`Overflow at ${width}px in ${issues}`);
  }
  assert.deepEqual(errors,[]);
  console.log(`Checked ${articles.length} articles and ${blocks.length} code blocks across six widths.`);
} finally { await browser.close(); }

// Opt in to static checks only. Examples include UI, hardware and network code.
if (process.env.IRIS_BIN) {
  const tmp=mkdtempSync(join(tmpdir(),'iris-book-'));
  try {
    const mains=blocks.filter(b=>b.info==='iris' && /\bdef main\(/.test(b.content));
    for (const [i,b] of mains.entries()) {
      const path=join(tmp,'example-'+i+'.iris');
      writeFileSync(path,b.content);
      const p=spawnSync(process.env.IRIS_BIN,['check',path],{encoding:'utf8'});
      if(p.error) throw p.error;
      assert.equal(p.status,0,b.content+'\n'+p.stderr);
    }
    console.log(`Checked ${mains.length} standalone IRIS programs.`);
  } finally { rmSync(tmp,{recursive:true,force:true}); }
}
