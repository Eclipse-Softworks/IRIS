// Unit test the renderer without a browser. Supply the base URL of a local
// test service with a replay loaded. Only the status and report APIs are read.
import assert from 'node:assert/strict';
import fs from 'node:fs';
import vm from 'node:vm';
const url = new URL(process.argv[2] || 'http://127.0.0.1:18765/');
assert.equal(url.hostname, '127.0.0.1');
const html = fs.readFileSync(new URL('../web/index.html', import.meta.url), 'utf8');
const code = fs.readFileSync(new URL('../web/atlas.js', import.meta.url), 'utf8');
const elements = Object.fromEntries([...html.matchAll(/id="([^"]+)"/g)].map(([,id]) =>
  [id, {clientWidth: 640, classList: {toggle(){}}, value: ''}]));
const context = vm.createContext({
  window: {}, document: {
    querySelectorAll: () => ['overview','objects','activity'].map(tab =>
      ({dataset: {tab}, classList: {toggle(){}}})),
    getElementById: id => {
      assert.ok(elements[id], id);
      return elements[id];
    }
  },
  fetch: (path,options) => {
    assert.equal(options.method, undefined);
    return fetch(new URL(path, url), options);
  },
  setInterval() {}, clearInterval() {}
});
await vm.runInContext(code+'\nvoid 0;', context);
for (let i=0; i<100 && !elements.status.textContent; i++) {
  await new Promise(resolve=>setTimeout(resolve, 20));
}
assert.equal(elements.status.textContent, 'Service online', elements.error.textContent);
elements.replay.onclick();
assert.match(elements.kpis.innerHTML,/48,351/);
assert.match(elements.chart.innerHTML,/polyline/);
assert.doesNotMatch(elements.chart.innerHTML,/NaN|undefined/);
assert.equal(elements.scores.innerHTML.match(/<tr /g).length,8);
assert.equal(elements.hold.hidden,true);
assert.match(elements.moment.textContent,/Shadow/);
elements.cursor.value = 16;
elements.cursor.oninput();
assert.match(elements.moment.textContent,/Rolled back/);
assert.match(elements.evidence.textContent,/Lean/);
vm.runInContext('change("activity",true)',context);
assert.match(elements.events.innerHTML,/Canary/);
assert.match(elements.events.innerHTML,/exceeded/);
if (!elements.picker.hidden) {
  elements.dataset.value = 1;
  elements.dataset.onchange();
  vm.runInContext('change("overview",true)',context);
  assert.match(elements.context.textContent,/holdout/);
  assert.equal(elements.cursor.value,elements.cursor.max);
  assert.doesNotMatch(elements.chart.innerHTML,/NaN|undefined/);
}
vm.runInContext('change("overview",false)',context);
assert.equal(elements.hold.hidden,false);
assert.equal(elements.stage.textContent,'Shadow');
console.log("Atlas dashboard renderer passed live, replay and activity checks");
