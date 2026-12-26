import MarkdownIt from 'markdown-it';

const md = new MarkdownIt();
export const esc = md.utils.escapeHtml;
const icons = {
  copy: 'M9 8h11v13H9z M15 5V3H4v12h2',
  check: 'M4 12l5 5L20 6',
  wrap: 'M3 5h18M3 11h13a4 4 0 0 1 0 8h-4m3-3-3 3 3 3M3 17h4',
  code: 'm7 7-5 5 5 5m10-10 5 5-5 5M14 4l-4 16',
  shell: 'm4 6 6 6-6 6m9 0h7',
  search: 'M17 10a7 7 0 1 1-14 0 7 7 0 1 1 14 0m-2 5 6 6',
  moon: 'M20.6 14.2A9 9 0 0 1 9.8 3.4a9 9 0 1 0 10.8 10.8Z',
  sun: 'M16 12a4 4 0 1 1-8 0 4 4 0 1 1 8 0M12 2v2m0 16v2M2 12h2m16 0h2M5 5l1 1m12 12 1 1M5 19l1-1M18 6l1-1',
  menu: 'M3 6h18M3 12h18M3 18h18',
  close: 'm6 6 12 12M18 6 6 18',
  right: 'M4 12h16m-7-7 7 7-7 7',
  left: 'M20 12H4m7-7-7 7 7 7',
  download: 'M4 15v5h16v-5M12 3v12m-5-5 5 5 5-5',
  book: 'M12 6Q7 3 2 5v14q5-2 10 1 5-3 10-1V5q-5-2-10 1v14',
  down: 'm6 9 6 6 6-6'
};
export const icon = name => `<svg class="icon i-${name}" aria-hidden="true" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><path d="${icons[name]}"/></svg>`;

// Overlapping ellipses keep the aperture sharp at print resolution.
export const aperture = `<svg class="aperture" viewBox="0 -28 232 188" aria-hidden="true">
  <g stroke="currentColor" fill="none" stroke-width=".85">${Array.from({length:36},(_,i)=>
    `<ellipse cx="116" cy="89" rx="76" ry="23" transform="rotate(${10*i} 116 66)"/>`).join('')}</g>
  <circle cx="116" cy="66" r="16" fill="#ffb834"/>
  <circle cx="174" cy="10" r="5" fill="#ffb834"/>
</svg>`;
const keywords = new Set('def val var let pub type record choice enum model trait impl for in while loop break continue return if else when match as to where by step async await spawn par const defer bring effect handle with resume raise try catch dyn move mut copy self unsafe extern static import select'.split(' '));
const types = new Set('i8 i16 i32 i64 u8 u16 u32 u64 f32 f64 usize bool str unit list map option result tensor channel atomic'.split(' '));
function highlight(line, lang) {
  if (lang === 'text' || lang === 'bnf') return esc(line);
  const shell = lang === 'sh' || lang === 'powershell';
  const tokens = line.match(/\/\/.*|#.*|f?"(?:\\.|[^"\\])*"|'[^']*'|\b(?:0[xX][\da-fA-F_]+|\d[\d_]*(?:\.\d+)?(?:[eE][+-]?\d+)?)(?:[iuf]\d+)?\b|--?[\w-]+|\$?[\w]+|=>|->|./gu) ?? [];
  return tokens.map((word,i) => {
    let style;
    if (/^(\/\/|#)/.test(word)) style = 'comment';
    else if (/^f?["']/.test(word)) style = 'string';
    else if (/^\d|^(true|false|none)$/.test(word)) style = 'number';
    else if (shell) {
      if (/^(iris|git|cd|cargo|Remove-Item)$/.test(word)) style = 'func';
      else if (word.startsWith('-')) style = 'type';
    } else if (keywords.has(word) || /^(->|=>)$/.test(word)) style = 'keyword';
    else if (types.has(word) || /^[A-Z]/.test(word)) style = 'type';
    else if (/^\w/.test(word) && (tokens[i+1] === '(' || tokens[i-2] === 'def')) style = 'func';
    return style ? `<span class="tok-${style}">${esc(word)}</span>` : esc(word);
  }).join('');
}
md.renderer.rules.fence = (tokens, idx) => {
  const block = tokens[idx];
  const raw = block.content.replace(/\n$/, '');
  let lang = block.info.trim();
  if (lang === 'text' && /^(iris |# Stage)/.test(raw)) lang = 'sh';
  const label = raw.startsWith('def greet(name:') ? 'hello.iris' :
    ({iris:'IRIS',sh:'Terminal',powershell:'PowerShell',toml:'TOML',text:raw === 'Hello, IRIS!'?'Output':'Text',bnf:'Grammar'})[lang] || esc(lang);
  const lines = raw.split('\n');
  const numbered = lang === 'iris' || lang === 'toml';
  const code = lines.map((line,i)=>`<span class="line" data-line="${i+1}">${highlight(line,lang)}</span>`).join('\n');
  return `<figure class="snippet ${numbered?'numbered':''} ${lines.length > 27?'long':''} ${lang==='text'?'plain':''}">
    <figcaption>${icon(numbered?'code':'shell')}<span>${label}</span>
    <button type="button" data-wrap title="Wrap long lines" aria-label="Wrap long lines" aria-pressed="false">${icon('wrap')}</button>
    <button type="button" data-copy aria-label="Copy code">${icon('copy')}${icon('check')}<span>Copy</span></button></figcaption>
    <pre tabindex="0"><code>${code}</code></pre></figure>\n`;
};
md.renderer.rules.table_open = () => '<div class="table-wrap" tabindex="0"><table>';
md.renderer.rules.table_close = () => '</table></div>\n';
export const slug = s => s.toLowerCase().replace(/[^\p{L}\p{N}_ -]/gu,'').replace(/ /g,'-');
export function chapters(source) {
  const sections = [], used = new Set();
  let part = 'Introduction', article;
  const body = source.slice(source.indexOf('## Foreword')).replace(/^\\newpage\s*$/gm,'');
  const groups = md.parse(body, {});
  const license = source.slice(source.indexOf('## Copyright'), source.indexOf('## Table of Contents')).replace('\\newpage','');
  groups.push(...md.parse(license, {}));
  for (let i = 0; i < groups.length; i++) {
    const token = groups[i];
    if (token.type === 'hr') continue;
    if (token.type === 'heading_open') {
      const title = groups[i+1].content;
      let id = slug(title), n = 1;
      while (used.has(id)) id = slug(title)+'-'+n++;
      used.add(id);
      if (token.tag === 'h1') {
        part = title;
        i+=2;
        continue;
      }
      if (token.tag === 'h2') {
        const [,kind='',num='',name] = /^(?:(Chapter|Appendix) (\w+): )?(.+)$/.exec(title);
        if (!kind && sections.length) part = 'Colophon';
        article = {id,kind,num,name,part,sub:[],tokens:[]};
        sections.push(article);
        i+=2;
        continue;
      }
      token.attrSet('id',id);
      if (token.tag === 'h3') article.sub.push({id,title});
    }
    article.tokens.push(token);
  }
  for (const a of sections) {
    a.html = md.renderer.render(a.tokens,md.options,{}).replace(/<h3 id="([^"]+)">(\d+\.\d+) /g,'<h3 id="$1"><span class="section-number">$2</span> ');
  }
  return sections;
}
