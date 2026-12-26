import { readFileSync, writeFileSync } from 'node:fs';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { resolve } from 'node:path';
import { chapters, icon, esc, aperture, slug } from './render.mjs';
import { launch } from './browser.mjs';
import { PDFDocument, PDFName } from 'pdf-lib';

process.chdir(fileURLToPath(new URL('.',import.meta.url)));
const read = file => readFileSync(file,'utf8');
const data = file => readFileSync(file).toString('base64');
const source = read('../BOOK.md');
const version = source.match(/Version `([^`]+)`/)[1];
const all = chapters(source);
const first = all.find(a=>a.num==='1');
const groups = Map.groupBy(all, a => a.part);
const brand = `<img src="data:image/png;base64,${data('../../logo/iris-logo.png')}" alt="" width="36" height="36">`;
const fonts = ['inter','jetbrains-mono','source-serif-4'].map(name=>{
  const folder='node_modules/@fontsource-variable/'+name;
  return `/* ${read(folder+'/LICENSE')} */
   @font-face{font-family:${name};font-weight:300 800;font-display:swap;src:url(data:font/woff2;base64,${data(folder+'/files/'+name+'-latin-wght-normal.woff2')}) format('woff2')}`;
}).join('\n');
function number(a) {
  return a.kind==='Chapter' ? a.num.padStart(2,'0') : a.num;
}
function item(a) {
  return `<a href="#${a.id}"><span>${number(a)||icon('book')}</span>${esc(a.name)}</a>`;
}
const nav = [...groups].map(([part,items])=>
  items.length===1 ? item(items[0]) :
  `<details open><summary>${esc(part.replace(': ',' · '))}${icon('down')}</summary>${items.map(item).join('')}</details>`).join('');
const neighbor = (a,side) => a ? `<a href="#${a.id}" class="${side}">${icon(side)}<span><small>${side==='left'?'Previous':'Next'}</small>${esc(a.name)}</span></a>` : '';
const articles = all.map((a,i) => {
  const topic = a.part.replace(/^Part \w+: /,'');
  const kicker = a.num ? `${a.kind} ${number(a)}${a.kind==='Chapter'?' <b>/</b> '+esc(topic):''}` : 'The IRIS Book';
  return `<article id="${a.id}" class="${a===first?'active':''}" data-title="${esc(a.name)}">
    <div class="chapter-head"><div><div class="eyebrow">${kicker}</div><h1>${esc(a.name)}</h1></div>${aperture}</div>
    ${a.html}
    <footer>${neighbor(all[i-1],'left')}${neighbor(all[i+1],'right')}</footer>
  </article>`;
}).join('');
const contents = [...groups].map(([part,items])=>`<div class="toc-group"><strong>${esc(part)}</strong>${items.map(item).join('')}</div>`).join('');
const name = 'The-IRIS-Programming-Language';
const html = `<!doctype html>
<html lang="en"><head>
<meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>The IRIS Programming Language</title>
<meta name="author" content="Moon9t">
<style>${fonts}${read('reader.css')}${read('print.css')}</style></head>
<body>
<a class="skip" href="#reader">Skip to chapter</a>
<header><div class="bar">
  <button id="menu" aria-label="Chapters" aria-expanded="false" aria-controls="chapters">${icon('menu')}</button>
  <a class="brand" href="#${first.id}">${brand}<strong>IRIS</strong><span>The Book</span></a>
  <button id="search">${icon('search')}<span>Search the book</span><kbd>/</kbd></button>
  <div class="actions">
    <button id="size" title="Change text size" aria-label="Change text size">Aa</button>
    <button id="theme" title="Toggle color theme" aria-label="Toggle color theme">${icon('moon')}${icon('sun')}</button>
    <a class="pdf" download href="${name}.pdf" title="Download PDF" aria-label="Download PDF">${icon('download')}<span>PDF</span></a>
  </div>
</div><div id="progress"></div></header>
<div class="layout">
<button id="shade" aria-label="Close navigation" tabindex="-1"></button>
<nav id="chapters" aria-label="Book chapters">
  <div class="nav-head">Contents <button aria-label="Close" id="close">${icon('close')}</button></div>
  ${nav}
  <div class="edition">IRIS ${esc(version)} · Moon9t</div>
</nav>
<main id="reader" tabindex="-1">
  <section class="cover">${brand}<div>The IRIS Programming Language</div>${aperture}<span>Moon9t &nbsp; / &nbsp; ${esc(version)}</span></section>
  <section class="print-toc"><h1>Contents</h1>${contents}</section>
  ${articles}
</main>
<aside><nav id="sections" aria-label="On this page"></nav></aside>
</div>
<dialog aria-label="Search the book"><form method="dialog">${icon('search')}<input aria-label="Search text" placeholder="Search chapters, concepts, or code…" type="search" autocomplete="off"><button>Esc</button></form><div id="results"></div></dialog>
<div id="status" role="status"></div>
<script>const parts=${JSON.stringify(Object.fromEntries([...groups].map(([p,a])=>[slug(p),a[0].id])))};
${read('reader.js')}</script></body></html>`;
const path = resolve('../'+name+'.html');
writeFileSync(path,html);
console.log(`Wrote ${path}, ${all.length} articles`);
if (!process.argv.includes('--html')) {
  const browser=await launch();
  try {
    const page=await browser.newPage();
    await page.emulateMedia({media:'print'});
    await page.goto(pathToFileURL(path).href);
    await page.evaluate(()=>document.fonts.ready);
    // Relative links work beside BOOK.md. A PDF may travel on its own.
    await page.evaluate(()=>{
      document.title='The IRIS Programming Language';
      const base='https://github.com/Eclipse-Softworks/IRIS/blob/HEAD/docs/';
      for (const link of document.querySelectorAll('article a[href]')) {
        const href=link.getAttribute('href');
        if (!href.startsWith('#')) link.href=new URL(href,base).href;
      }
    });
    // Resolve Chromium's named link destinations before filling the printed
    // contents. Reserve space in CSS so the labels never shift a chapter.
    const options={printBackground:true,preferCSSPageSize:true,outline:true,tagged:true};
    async function pageNumbers(bytes) {
      const pdf=await PDFDocument.load(bytes);
      const refs=pdf.getPages().map(p=>p.ref.toString());
      const destinations=pdf.catalog.lookup(PDFName.of('Dests'));
      return all.map(a=>{
        const ref=destinations.lookup(PDFName.of(a.id)).get(0);
        const num=refs.indexOf(ref.toString())+1;
        if (!num) throw Error('Missing PDF chapter '+a.id);
        return num;
      });
    }
    const numbers=await pageNumbers(await page.pdf(options));
    await page.evaluate(pages=>{
      document.querySelectorAll('.print-toc a').forEach((a,i)=>a.dataset.page=pages[i]);
    },numbers);
    const final=await page.pdf(options);
    if (String(await pageNumbers(final))!==String(numbers)) throw Error('Printed contents shifted');
    const book=await PDFDocument.load(final);
    book.setAuthor('Moon9t');
    book.setTitle('The IRIS Programming Language');
    book.setSubject('IRIS '+version+' language guide and reference');
    writeFileSync(resolve('../'+name+'.pdf'),await book.save());
    console.log('PDF complete');
  } finally { await browser.close(); }
}
