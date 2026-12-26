"use strict";
const $ = id => document.getElementById(id);
const fmt = n => n.toLocaleString("en-US", {maximumFractionDigits: 1});
const pct = n => n == null ? "—" : (n > 0 ? "+" : "") + n.toFixed(2) + "%";
const date = d => new Date(d * 86400000).toLocaleDateString("en-GB", {day:"numeric",month:"short",year:"numeric", timeZone:"UTC"});
const bytes = b => {
  if (b == null) return "—";
  const k = Math.min(4, Math.floor(Math.log2(Math.max(1, b)) / 10));
  return fmt(b / (1024 ** k)) + " " + ["B","KiB","MiB","GiB","TiB"][k];
};
const esc = s => String(s).replaceAll("&","&amp;").replaceAll("<","&lt;").replaceAll(">","&gt;").replaceAll('"',"&quot;");
const colors = ["#adc0bf","#adc0bf","#6759bb","#adc0bf","#adc0bf","#e19144","#5d95b7","#038577"];
let tab = "overview", report = null, live = null, offline = false, offset = 0, busy = false;
const active = () => offline ? report : live;
let playing = null;
let reports = [];
const reviews = d => d.journal.filter(x=>x.kind==="review").reverse();
function stop(){
  clearInterval(playing);
  playing=null;
  $("play").textContent="▶ Play";
}
function playback(d){
  const history=reviews(d), cursor=$("cursor");
  $("timeline").hidden=history.length<2;
  if(history.length<2) return;
  if(Number(cursor.max)!==history.length){
    cursor.max=history.length;
    cursor.value=history.length;
  }
  const i=Number(cursor.value)-1, r=history[i];
  const which=r.rollback&&i>0?history[i-1].policy:r.policy;
  const name=which==="90 days"?"Deployed":which;
  const p=r.deltas[d.tracks.findIndex(t=>t.name===name)], base=r.deltas[2];
  const reduction=base[2]?pct(100*(1-p[2]/base[2])):"—";
  $("step").textContent=(i+1)+" / "+history.length;
  $("moment").textContent=date(r.day)+" · "+(r.rollback?"Rolled back to baseline":r.stage)+" · "+r.reason;
  $("evidence").textContent=name+" · Storage savings "+reduction+" · "+fmt(p[0])+" fills vs "+fmt(base[0])+" at 90 days. Overview totals cover the full run.";
}
$("cursor").oninput=()=>{stop();playback(active());chart(active());};
$("play").onclick=()=>{
  if(playing){stop();return;}
  const slider=$("cursor");
  if(slider.value===slider.max)slider.value=1;
  playback(active());chart(active());$("play").textContent="Ⅱ Pause";
  playing=setInterval(()=>{
    slider.value=Number(slider.value)+1;
    playback(active());chart(active());
    if(slider.value===slider.max)stop();
  },1200);
};

async function api(url, options={}) {
  const res = await fetch(url, { ...options, headers:{"X-Atlas":"1",...options.headers} });
  const json = await res.json();
  if (!res.ok) throw Error(json.error || "Request failed");
  return json;
}
function warn(error) {
  $("error").textContent = error.message;
  $("error").hidden = false;
}

function chart(data) {
  const history = reviews(data);
  const points = history.map(x=>[x.day, ...[7,2,5,6].map(i=>x.deltas[i][2]/x.days)]);
  $("interval").textContent = history.length ? "WINDOW AVERAGES" : "AWAITING REVIEWS";
  if (points.length < 2) {
    $("chart").innerHTML = '<div class="empty"><p>Storage trends appear after two reviews. Each review needs at least 7 days and 128 observations.</p></div>';
    return;
  }
  const W = Math.max(320, $("chart").clientWidth), H = 200, x0 = 77, y0 = 14;
  const xx = i => x0 + (W-x0-14)*i/(points.length-1);
  const max = Math.max(1,...points.flatMap(x=>x.slice(1)))*1.06;
  const yy = n => y0 + (H-40)*(1-n/max);
  let svg = '<svg role="img" aria-label="Mean storage by review window" viewBox="0 0 '+W+' '+H+'"><defs><linearGradient id="fill" x1="0" y1="0" x2="0" y2="1"><stop stop-color="#17a785" stop-opacity=".18"/><stop offset="1" stop-color="#17a785" stop-opacity=".01"/></linearGradient></defs>';
  for(let i=0;i<=4;i++) {
    const n=max*i/4, y=yy(n);
    svg+='<path d="M'+x0+','+y+' H'+W+'" stroke="#e2eae9"/><text x="0" y="'+(y+4)+'">'+bytes(n)+'</text>';
  }
  const step = Math.ceil(points.length / Math.max(2,Math.floor((W-x0)/85)));
  points.forEach((p,i)=>{
    if(i%step===0) svg+='<text x="'+Math.min(W-24,xx(i))+'" y="196" text-anchor="middle">'+date(p[0]).slice(0,-5)+'</text>';
  });
  for(const k of [1,3,4,2]) {
    const coords = points.map((p,i)=>xx(i)+","+yy(p[k])).join(" ");
    const color = colors[[0,7,2,5,6][k]];
    if(k===1) svg+='<polygon points="'+x0+','+yy(0)+' '+coords+' '+xx(points.length-1)+','+yy(0)+'" fill="url(#fill)"/>';
    svg+='<polyline points="'+coords+'" stroke="'+color+'" fill="none" stroke-linejoin="round" stroke-width="'+(k===1?3:2)+'" '+(k===2?'stroke-dasharray="5 5"':'')+'/>';
    points.forEach((p,i)=>{svg+='<circle r="3" cx="'+xx(i)+'" cy="'+yy(p[k])+'" fill="'+color+'"><title>'+date(p[0])+' · '+bytes(p[k])+'</title></circle>';});
  }
  const selected=Number($("cursor").value)-1;
  const x=xx(selected);
  svg+='<path d="M'+x+' 8V175" stroke="#184a50" stroke-dasharray="2 3"/>';
  svg+='<circle r="5" cx="'+x+'" cy="'+yy(points[selected][1])+'" fill="#085e54" stroke="white" stroke-width="2"/>';
  $("chart").innerHTML = svg+"</svg>";
}

function overview(d) {
  const a=d.tracks[7];
  const kpis=[
    ["Requests",fmt(d.requests),fmt(d.keys)+" distinct keys"],
    ["Policy hit rate",d.requests?fmt(100*a.hits/d.requests)+"%":"—",fmt(a.fills)+" modeled fills"],
    [offline||d.advisor?"Mean storage":"Stored payloads",bytes(offline||d.advisor?a.mean_bytes:d.physical),
      offline||d.advisor?fmt(d.elapsed_days)+" days observed":bytes(d.capacity)+" budget incl. grace"],
    ["Storage saved",pct(a.saved_pct),"Byte-days vs 90 days"]
  ];
  $("kpis").innerHTML=kpis.map(([l,v,c])=>'<div class="card"><span>'+l+'</span><strong>'+v+'</strong><small>'+c+'</small></div>').join("");
  $("impact").hidden=offline||!!d.advisor;
  if(!offline&&!d.advisor) {
    $("impact").innerHTML='<h2>Live cache performance</h2><p>'+fmt(d.renders||0)+' JPEG renders · '+
      fmt(d.render_hits||0)+' thumbnail reuses · '+fmt(d.saved_render_ms||0)+' ms of estimated render time avoided · '+
      bytes(d.served_bytes||0)+' served from cache</p><p>'+fmt(d.evictions||0)+' capacity evictions ('+
      bytes(d.evicted_bytes||0)+') · '+fmt(d.bypasses||0)+' responses served without storage. Policy estimates below exclude capacity evictions.</p>';
  }
  $("generation").textContent="GEN "+String(d.generation).padStart(2,"0");
  $("stage").textContent=d.stage;
  $("desc").textContent=({
    Hold:"New leases use 90 days. Existing deadlines remain unchanged.",
    Shadow:"Testing Lean and Reserve alongside 90-day leases. New objects use the baseline.",
    Canary:d.current+" is assigning lifetimes for 10% of keys. Others stay on 90 days.",
    Active:d.current+" is choosing new lifetimes. Cost limits remain in force."
  })[d.stage];
  $("progress").innerHTML=[0,1,2].map(i=>'<i class="'+(i<=["Shadow","Canary","Active"].indexOf(d.stage)?"on":"")+'"></i>').join("");
  $("detail").textContent=(d.calibrated?"Historical profile · ":"")+fmt(d.windows)+" reviews · "+(d.cooldown?d.cooldown+" cooldown windows":d.streak?d.current+" won once":fmt(d.rows)+" pending observations");
  $("hold").hidden=offline;
  $("hold").textContent=d.paused?"Resume learning":"Pin to 90 days";
  const top=Math.max(1,...d.tracks.map(p=>p.mean_bytes||0));
  $("scores").innerHTML=[7,2,5,6,0,1,3,4].map(i=>{
    const p=d.tracks[i];
    const rail='<span class="rail"><i style="width:'+100*p.mean_bytes/top+'%;background:'+colors[i]+'"></i></span>';
    return '<tr class="'+(i===7?"deployed":"")+'"><td>'+esc(p.name)+'</td><td>'+rail+'<span class="measure">'+bytes(p.mean_bytes)+'</span></td><td class="'+(p.saved_pct<0?"loss":"saving")+'">'+pct(p.saved_pct)+'</td><td>'+fmt(p.fills)+'</td><td>'+(d.requests?fmt(p.hits*100/d.requests)+"%":"—")+'</td><td>'+fmt(p.work_ms)+' ms</td><td>'+fmt(p.keys_now)+'</td></tr>';
  }).join("");
  playback(d);
  chart(d);
}

async function inventory() {
  const url="/v1/objects?offset="+offset+"&prefix="+encodeURIComponent($("filter").value);
  const page=await api(url);
  $("inventory").innerHTML=page.objects.map(o=>{
    const name=esc(o.key);
    const link=(o.status==="Retained"||o.status==="Grace")?'<a title="Retrieve and record one request" download="'+name+'" href="/v1/cache/'+encodeURIComponent(o.key)+'">'+name+'</a>':name;
    return '<tr><td>'+link+'</td><td>'+bytes(o.bytes)+'</td><td>'+fmt(o.requests)+'</td><td>'+esc(o.lease)+'</td><td>'+date(o.expires)+'</td><td>'+esc(o.status)+'</td></tr>';
  }).join("")||'<tr><td colspan="6">No matching objects.</td></tr>';
  $("prev").disabled=offset===0;
  $("next").disabled=!page.more;
}

function render() {
  if (!live) return;
  const d=active();
  $("title").textContent={overview:"Retention overview",objects:"Cached objects",activity:"Controller activity"}[tab];
  $("upload").hidden=live.advisor;
  $("context").textContent=live.advisor&&!offline?"Advisory mode · Metadata only · No stored payloads":tab==="objects"?"Live inventory · Selecting a key retrieves its bytes and counts an access.":offline?
    "Offline replay · "+d.label+" · "+date(d.first)+" – "+date(d.as_of):
    "Local service · "+fmt(live.hits)+" hits · "+fmt(live.misses)+" misses · "+fmt(live.restored)+" restored from grace";
  $("switch").hidden=!report||tab==="objects";
  $("picker").hidden=!offline||reports.length<2;
  $("live").textContent=live.advisor?"Live advice":"Live cache";
  $("live").classList.toggle("selected",!offline);
  $("replay").classList.toggle("selected",offline);
  for(const b of document.querySelectorAll("[data-tab]")){
    $(b.dataset.tab).hidden=tab!==b.dataset.tab;
    b.classList.toggle("selected",tab===b.dataset.tab);
  }
  if(tab==="overview") overview(d);
  if(tab==="objects") inventory().catch(warn);
  if(tab==="activity") $("events").innerHTML=d.journal.map(e=>'<div class="event"><time>'+date(e.day)+'</time><strong>'+esc(e.stage||"Sweep")+'</strong><span>'+esc(e.reason)+'</span><small>'+esc(e.policy||"")+(e.rows?" · "+fmt(e.rows)+" events":"")+'</small></div>').join("")||'<p class="muted">No decisions yet. Reviews and operator changes will appear here.</p>';
}

async function refresh() {
  if(busy) return;
  busy=true;
  try{
    const next=await api("/v1/status");
    if(next.comparison&&!report){
      reports=next.report_count>1?await api("/v1/reports"):[await api("/v1/report")];
      report=reports[0];
      $("dataset").innerHTML=reports.map((r,i)=>'<option value="'+i+'">'+esc(r.label)+'</option>').join("");
      offline=false;
    }
    live=next;
    $("error").hidden=true;
    $("status").textContent="Service online";
    $("pulse").className="up";
    $("stamp").textContent="Updated "+new Date().toLocaleTimeString();
    render();
  }catch(error){$("status").textContent="Disconnected";$("pulse").className="";warn(error);}
  finally{busy=false;}
}

function change(page, useReport){
  stop();
  if(useReport) clearPreview();
  tab=page;
  offline=useReport;
  $("notice").hidden=true;
  render();
}
document.querySelectorAll("[data-tab]").forEach(b=>b.onclick=()=>change(b.dataset.tab,b.dataset.tab==="objects"?false:offline));
$("live").onclick=()=>change(tab,false);
$("replay").onclick=()=>change(tab,true);
$("dataset").onchange=()=>{
  report=reports[Number($("dataset").value)];
  $("cursor").max=0;
  change(tab,true);
};
$("filter").oninput=()=>{offset=0;inventory().catch(warn);};
$("prev").onclick=()=>{offset=Math.max(0,offset-50);inventory().catch(warn);};
$("next").onclick=()=>{offset+=50;inventory().catch(warn);};
$("hold").onclick=async()=>{
  $("hold").disabled=true;
  try{await api(live.paused?"/v1/resume":"/v1/hold",{method:"POST"});await refresh();}
  catch(e){warn(e);}finally{$("hold").disabled=false;}
};
$("export").onclick=()=>{
  const a=document.createElement("a");
  a.href=URL.createObjectURL(new Blob([JSON.stringify(active(),null,2)],{type:"application/json"}));
  a.download=offline?"atlas-replay.json":"atlas-live.json";a.click();
  setTimeout(()=>URL.revokeObjectURL(a.href),1000);
};
let lastFile=null, previewURL=null, lastWidth=null;
function clearPreview(){
  if(previewURL) URL.revokeObjectURL(previewURL);
  previewURL=lastFile=null;
  $("preview").hidden=true;
}
function privacy(){
  $("privacy").textContent=$("renderer").value==="atlas"?
    "Send the original to Atlas on this computer. Only the generated JPEG is cached. Atlas may evict it when space runs low.":
    "Your browser creates a JPEG. Only the derivative goes to the local cache. Atlas may expire it.";
}
$("renderer").onchange=privacy;
$("upload").onclick=()=>{
  $("message").textContent="";
  $("mode").hidden=!live.renderer;
  $("renderer").value=live.renderer?"atlas":"browser";
  privacy();$("add").showModal();
};
$("dismiss").onclick=clearPreview;
async function requestImage(file,width){
  const start=performance.now();
  const res=await fetch("/v1/thumb/"+width,{method:"POST",body:file,headers:{"X-Atlas":"1"}});
  if(!res.ok)throw Error((await res.json()).error);
  const jpeg=await res.blob(), time=performance.now()-start;
  clearPreview();lastFile=file;lastWidth=width;
  previewURL=URL.createObjectURL(jpeg);
  $("result").src=$("download").href=previewURL;
  const header=k=>res.headers.get("X-Atlas-"+k);
  $("response").textContent="JPEG · "+header("Status")+" · "+bytes(jpeg.size)+" · "+fmt(time)+" ms";
  $("diagnostics").textContent="Policy "+header("Policy")+" · Proposed lifetimes for a new fill are "+header("Lean-Days")+" days for Lean and "+header("Reserve-Days")+" days for Reserve.";
  change("overview",false);
  $("preview").hidden=false;
  await refresh();
}
$("again").onclick=async()=>{
  $("again").disabled=true;
  try{await requestImage(lastFile,lastWidth);}catch(e){warn(e);}finally{$("again").disabled=false;}
};
$("cancel").onclick=()=>$("add").close();
$("form").onsubmit=async e=>{
  e.preventDefault();
  $("save").disabled=true;
  try{
    const start=performance.now(), file=$("image").files[0];
    if(file.size>16777216) throw Error("Choose a file smaller than 16 MiB.");
    if($("renderer").value==="atlas"){
      await requestImage(file,Number($("width").value));
      $("add").close();$("form").reset();return;
    }
    clearPreview();
    const bitmap=await createImageBitmap(file);
    const max=Number($("width").value);
    const ratio=Math.min(1,max/bitmap.width,2*max/bitmap.height);
    const c=document.createElement("canvas");
    c.width=Math.max(1,Math.round(bitmap.width*ratio));c.height=Math.max(1,Math.round(bitmap.height*ratio));
    c.getContext("2d").drawImage(bitmap,0,0,c.width,c.height);bitmap.close();
    const blob=await new Promise(resolve=>c.toBlob(resolve,"image/jpeg",.85));
    const cost=Math.max(.01,performance.now()-start);
    const hash=await crypto.subtle.digest("SHA-256",await blob.arrayBuffer());
    const key="image-"+Array.from(new Uint8Array(hash),n=>n.toString(16).padStart(2,"0")).join("")+".jpg";
    const saved=await api("/v1/cache/"+key,{method:"PUT",body:blob,headers:{"X-Render-Ms":String(cost)}});
    $("add").close();$("form").reset();offset=0;$("filter").value="";
    change("objects",false);
    $("notice").textContent="Thumbnail "+saved.status+" · "+bytes(saved.bytes)+" · "+saved.lease+
      " · Proposed lifetimes on this request: Lean "+saved.lean_days+"d / Reserve "+saved.reserve_days+"d.";
    $("notice").hidden=false;
    await refresh();
  }catch(err){$("message").textContent=err.message;}finally{$("save").disabled=false;}
};
$("contour").innerHTML=Array.from({length:19},(_,i)=>'<ellipse cx="148" cy="92" rx="'+(22+i*7)+'" ry="'+(13+i*4)+'" fill="none" stroke="#51c8aa" stroke-width=".9" transform="rotate('+(-60+i*2)+' 148 92)"/>').join("");
window.onresize=()=>{if(live&&tab==="overview")chart(active());};
refresh();
setInterval(()=>{if(!document.hidden)refresh();},5000);
