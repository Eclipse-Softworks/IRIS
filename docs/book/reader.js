const $ = selector => document.querySelector(selector);
const $$ = selector => [...document.querySelectorAll(selector)];
const root = document.documentElement;
const current = $('article.active');
const chapters = $('#chapters');
const rail = $('#sections');
const dialog = $('dialog');
const input = $('dialog input');
const results = $('#results');
const mobile = matchMedia('(max-width:900px)');
function pref(name,value) {
  try {
    if (value===undefined) return localStorage.getItem('iris-book-'+name);
    localStorage.setItem('iris-book-'+name,value);
  } catch {} // A local file can run with storage disabled.
}
let size = Number(pref('size')) || 16;
function resize() {
  root.style.setProperty('--size',size+'px');
  $('#size').title='Change text size ('+size+'px)';
}
resize();
root.toggleAttribute('data-dark',pref('theme')==='dark');
$('#theme').onclick=()=>{
  const dark = root.toggleAttribute('data-dark');
  pref('theme',dark?'dark':'light');
};
$('#size').onclick=()=>{
  size = size>=20?16:size+2;
  pref('size',size);
  resize();
  announce('Text size '+size+' px');
};
let timeout;
function announce(message) {
  $('#status').textContent=message;
  clearTimeout(timeout);
  timeout=setTimeout(()=>$('#status').textContent='',1800);
}
function menu(open) {
  document.body.classList.toggle('open',open);
  $('#menu').setAttribute('aria-expanded',open);
  $('header').inert = $('#reader').inert = open;
  if (open) {
    $('#close').focus();
    chapters.querySelector('[aria-current]').scrollIntoView({block:'nearest'});
  } else if (mobile.matches) $('#menu').focus({preventScroll:true});
}
$('#menu').onclick=()=>menu(true);
$('#close').onclick=$('#shade').onclick=()=>menu(false);
mobile.onchange=()=>{if(document.body.classList.contains('open')) menu(false)};

let heads=[], selected;
function progress() {
  const h = heads.findLast(h=>h.getBoundingClientRect().top<130) || heads[0];
  if (h && h!==selected) {
    selected=h;
    for (const a of rail.querySelectorAll('a')) {
      if (a.hash==='#'+h.id) a.setAttribute('aria-current','location');
      else a.removeAttribute('aria-current');
    }
  }
  const max=root.scrollHeight-innerHeight;
  $('#progress').style.width=(max>0?Math.min(100,scrollY*100/max):100)+'%';
}
function show() {
  let hash=location.hash.slice(1);
  try { hash=decodeURIComponent(hash); } catch {}
  const jump=document.getElementById(Object.hasOwn(parts,hash)?parts[hash]:hash);
  if (hash==='reader') { $('#reader').focus();return; }
  const active=jump?.closest('article') || current;
  $('article.active').classList.remove('active');
  active.classList.add('active');
  document.title=active.dataset.title+' — The IRIS Programming Language';
  const navLink=chapters.querySelector('a[href="#'+active.id+'"]');
  chapters.querySelector('[aria-current]')?.removeAttribute('aria-current');
  navLink.setAttribute('aria-current','page');
  const parent=navLink.closest('details');
  if (parent) parent.open=true;
  if (!mobile.matches) {
    const rect=navLink.getBoundingClientRect();
    if (rect.top<90 || rect.bottom>innerHeight-30) chapters.scrollTop+=rect.top-innerHeight/2;
  }
  heads=[...active.querySelectorAll('h3')];
  selected=null;
  rail.replaceChildren();
  if (heads.length) {
    const label=document.createElement('strong');
    label.textContent='On this page';
    rail.append(label);
    for (const heading of heads) {
      const a=document.createElement('a');
      a.href='#'+heading.id;
      const number=heading.querySelector('.section-number');
      if (number) a.append(number.cloneNode(true));
      a.append(heading.textContent.slice(number?.textContent.length||0).trim());
      rail.append(a);
    }
  }
  if (jump && jump!==active && active.contains(jump)) jump.scrollIntoView();
  else window.scrollTo(0,0);
  progress();
}
window.addEventListener('hashchange',show);
window.addEventListener('scroll',progress,{passive:true});
window.addEventListener('resize',progress);
history.scrollRestoration='manual';
show();
document.fonts.ready.then(show);
document.addEventListener('click',event=>{
  const anchor=event.target.closest('a[href^="#"]');
  if (!anchor || event.ctrlKey || event.metaKey || event.shiftKey) return;
  if (dialog.open) dialog.close();
  if (document.body.classList.contains('open')) menu(false);
  if (anchor.hash===location.hash) {event.preventDefault();show()}
});
$('#reader').addEventListener('click',async event=>{
  const button=event.target.closest('button');
  if (!button) return;
  const fig=button.closest('figure');
  if (button.hasAttribute('data-wrap')) {
    button.setAttribute('aria-pressed',fig.classList.toggle('wrap'));
    return;
  }
  const text=fig.querySelector('code').textContent;
  try { await navigator.clipboard.writeText(text); }
  catch {
    const field=document.createElement('textarea');
    field.value=text;
    field.style.cssText='position:fixed;opacity:0;top:0';
    document.body.append(field);
    field.select();
    let copied=false;
    try { copied=document.execCommand('copy'); } catch {}
    field.remove();
    button.focus({preventScroll:true});
    if (!copied) return announce('Select the code and copy it manually.');
  }
  button.classList.add('copied');
  button.querySelector('span').textContent='Copied';
  announce('Code copied');
  setTimeout(()=>{
    button.classList.remove('copied');
    button.querySelector('span').textContent='Copy';
  },1700);
});

// Index the rendered prose and examples locally, including hidden chapters.
const index=[];
for (const article of $$('article')) {
  let entry;
  for (const node of article.children) {
    if (node.matches('footer')) continue;
    if (node.matches('.chapter-head,h3,h4')) {
      entry={title:node.querySelector('h1')?.textContent||node.textContent,
        chapter:article.dataset.title,id:node.id||article.id,body:''};
      index.push(entry);
    } else entry.body+=' '+node.textContent.replace(/\s+/g,' ');
  }
}
function search() {
  const q=input.value.trim().toLowerCase();
  results.replaceChildren();
  const found=q ? index.filter(e=>(e.title+' '+e.body).toLowerCase().includes(q))
    .sort((a,b)=>Number(b.title.toLowerCase().includes(q))-Number(a.title.toLowerCase().includes(q))) :
    index.filter(e=>e.title===e.chapter);
  for (const e of found) {
    const a=document.createElement('a');
    a.href='#'+e.id;
    highlightMatch(a,e.title,q);
    const pos=e.body.toLowerCase().indexOf(q);
    if (q && (pos>=0 || e.chapter!==e.title)) {
      const small=document.createElement('small');
      const end=pos+Math.max(q.length+45,95);
      const context=pos<0?e.chapter:(pos>42?'…':'')+e.body.slice(Math.max(0,pos-42),end).trim()+(end<e.body.length?'…':'');
      highlightMatch(small,context,q);
      a.append(small);
    }
    results.append(a);
  }
  if (!found.length) results.textContent='No matches. Try a shorter phrase or a function name.';
  results.scrollTop=0;
}
function highlightMatch(parent,text,q) {
  const i=q?text.toLowerCase().indexOf(q):-1;
  if (i<0) {parent.textContent=text;return}
  const mark=document.createElement('mark');
  mark.textContent=text.slice(i,i+q.length);
  parent.append(text.slice(0,i),mark,text.slice(i+q.length));
}
$('#search').onclick=()=>{input.value='';search();dialog.showModal();input.focus()};
input.oninput=search;
dialog.addEventListener('click',event=>{if (event.target===dialog) dialog.close()});
document.addEventListener('keydown',e=>{
  if (dialog.open) {
    if (e.key==='Enter' && e.target===input) {e.preventDefault();results.querySelector('a')?.click()}
    if (e.key==='ArrowDown' || e.key==='ArrowUp') {
      e.preventDefault();
      const next=e.key==='ArrowDown'?(e.target===input?results.querySelector('a'):e.target.nextElementSibling):e.target.previousElementSibling;
      (next?.matches('a')?next:input).focus();
    }
  } else if (e.key==='Escape' && document.body.classList.contains('open')) menu(false);
  else if ((e.key==='/' && !e.ctrlKey && !e.altKey) || (e.key==='k' && (e.metaKey||e.ctrlKey))) {
    e.preventDefault();
    if(document.body.classList.contains('open')) menu(false);
    $('#search').click();
  }
});
