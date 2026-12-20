// This function also runs from standalone reports. Keep it independent of workstation state.
function benchmarkCharts(host, runs, saved = '', online = false) {
  const root = host.attachShadow({mode: 'open'});
  root.innerHTML = `<style>
    :host{display:block;min-width:0;color:var(--text,#e4ece8);font:13px/1.4 system-ui,sans-serif;font-variant-numeric:tabular-nums}
    *{box-sizing:border-box}
    section{--ink:var(--text,#e4ece8);overflow:auto;--edge:var(--border,#2a393c);--dim:var(--muted,#a2b4b1);--paper:var(--surface,#111719);--blue:var(--rx,#66adff);--green:var(--buy,#40d3ac);--bad:var(--sell-bright,#fb937f);
      background:var(--paper);border:1px solid var(--edge);border-radius:9px;padding:14px;min-width:0}
    header,nav,footer,.row{display:flex;align-items:center;flex-wrap:wrap;gap:7px}
    header,.row{justify-content:space-between}
    h2{margin:0;font-size:16px}p{margin:6px 0 0}
    button,select{font:inherit;color:inherit;background:var(--paper);cursor:pointer;max-width:100%;border:1px solid var(--edge);border-radius:6px;padding:5px 8px}
    button:hover,select:hover,button[aria-current=true]{border-color:currentColor}
    button[aria-current=true]{color:var(--green);background:color-mix(in srgb,var(--green) 9%,transparent)}
    button[aria-pressed=false]{opacity:.55;text-decoration:line-through}
    button:disabled{opacity:.45;cursor:default}
    #runs button{overflow:hidden;white-space:nowrap;text-overflow:ellipsis;max-width:100%}
    nav{margin-top:10px}
    label,small,p,footer,#total{font-size:12px;color:var(--dim)}
    select{color:inherit}#total{border-block:1px solid var(--edge);padding:9px 0}
    svg{display:block;width:100%;cursor:crosshair;touch-action:pan-y;user-select:none}
    #detail{border:1px solid var(--edge);border-radius:6px;padding:8px 10px;overflow:auto}
    table{border-spacing:0;width:100%;font-size:12px;white-space:nowrap}
    th,td{text-align:right;padding:3px 5px}th{font-weight:500;color:var(--dim)}th:first-child,td:first-child{text-align:left;padding-left:0}
    footer{margin-top:10px}#status{overflow-wrap:anywhere}#range{color:inherit}
    .bad{color:var(--bad)}.good{color:var(--green)}[hidden]{display:none}
    @media(max-width:600px){section{padding:9px}th,td{padding:2px 3px;font-size:11px}}
  </style><section>
    <header><h2>Latency analysis</h2><div><button id="reset">Reset zoom</button> <button id="expand">Expand</button></div></header>
    <nav id="runs" aria-label="Visible runs"></nav>
    <nav id="views" aria-label="Analysis view"></nav>
    <nav>
      <select id="metric" aria-label="Latency metric"></select>
      <label>Percentile <select id="quantile"></select></label>
      <label>Bucket <select id="bucket"></select></label>
    </nav>
    <nav id="total"></nav>
    <svg id="plot" xmlns="http://www.w3.org/2000/svg" tabindex="0" role="group" aria-describedby="detail"></svg>
    <div id="detail" role="tooltip"></div>
    <p id="hint"></p>
    <footer><button id="svg">SVG</button><button id="png">PNG</button><button id="csv">CSV</button>
      <button id="raw">Raw histogram JSON</button><button id="link">Copy link</button><button id="save">Save view as HTML</button>
      <input type="file" accept=".json" id="files" multiple hidden>
      <button id="pool" title="Choose full Raw JSON files from multiple generators. Pool by elapsed second and save offline HTML.">Pool nodes…</button>
    </footer>
    <p id="status" role="status"></p>
  </section>`;
  const $ = id => root.getElementById(id);
  const plot = $('plot'), section = root.querySelector('section');
  const number = n => n.toLocaleString('en-US', {maximumFractionDigits: 1});
  const stamp = (r, t) => new Date(r.origin_ms + t * 1000).toISOString();
  const text = s => String(s).replaceAll('&','&amp;').replaceAll('<','&lt;').replaceAll('>','&gt;');
  const titles = {
    ack_service:'New → Ack', ack_corrected:'Scheduled → Ack', first_fill:'New → First fill',
    full_fill:'New → Full fill', replace_ack:'Replace → Ack', cancel_ack:'Cancel → Ack',
    order_forward:'DMA · Order forward', ack_return:'DMA · Ack return', combined_ack:'DMA · Forward + Ack return',
    fill_return:'DMA · Fill return', partial_fill_return:'DMA · Partial fill return',
    full_fill_return:'DMA · Full fill return', pending_new:'New → OMS Pending New',
    broker_ack:'Broker · Ack', broker_first_fill:'Broker · First fill', broker_full_fill:'Broker · Full fill'
  };
  const views = {time:'Timeline', heat:'Heatmap', rate:'Latency vs rate', tail:'Percentile curve'};
  if (runs.length === 2) views.delta = 'Regression';
  if (runs.some(r => r.ladder.length)) views.ladder = 'Capacity ladder';
  const quantiles = [50,90,95,99,99.9,99.99,100];
  const widths = [0,1,2,5,10,30,60,300,900,3600];
  const label = q => q === 100 ? 'Max' : 'p'+q;
  const keys = Object.keys(titles).filter(key => key === 'ack_service' ||
    runs.some(r => r.dma[key] || r.workers.some(w => w.intervals_ns[key])));
  for (const key of keys) $('metric').add(new Option(titles[key],key));
  for (const q of quantiles) $('quantile').add(new Option(label(q),q));
  for (const b of widths) $('bucket').add(new Option(b ? b+' s' : 'Auto',b));
  let duration = 1;
  for (const r of runs) {
    duration = Math.max(duration,(r.counters.at(-1)?.second ?? 0)+1);
    for (const source of [r.dma,...r.workers.map(w=>w.intervals_ns)]) {
      for (const rows of Object.values(source)) {
        for (const t of Object.keys(rows)) duration=Math.max(duration,Number(t)+1);
      }
    }
  }
  const ids = runs.map(r => r.id).join(',');
  const args = new URLSearchParams(location.hash.slice(1));
  const state = args.get('runs') === ids ? args : new URLSearchParams(saved);
  if (args.get('runs')?.split(',')[0]===runs[0].id && args.get('runs')!==ids) {
    for (const key of ['metric','p','bucket','from','to','at','view']) {
      if (args.has(key)) state.set(key,args.get(key));
    }
  }
  const index = (key, min, max, fallback) => {
    const n = Number(state.get(key));
    return state.has(key) && Number.isInteger(n) && n>=min && n<=max ? n : fallback;
  };
  let lo = index('from',0,duration-1,0), hi = index('to',lo+1,duration,duration);
  let pinned = index('at',lo,hi-1,lo);
  let view = Object.hasOwn(views,state.get('view')) ? state.get('view') : 'time';
  let metric = keys.includes(state.get('metric')) ? state.get('metric') : keys[0];
  let percentile = quantiles.includes(+state.get('p')) ? +state.get('p') : 99;
  let bucket = widths.includes(+state.get('bucket')) ? +state.get('bucket') : 0;
  let visible = index('show',1,(1 << runs.length)-1,(1 << runs.length)-1);
  let groups, selected, totals, step, latency, drag, hit, highlight, active, bands;
  let tailIndex = index('tail',0,quantiles.length-1,3);
  let ladderIndex = index('step',0,Math.max(...runs.map(r=>r.ladder.length))-1,0);
  const name = i => i ? 'Baseline' : 'Current';
  const color = i => i ? 'var(--green)' : 'var(--blue)';
  function params() {
    return new URLSearchParams({runs:ids,show:visible,from:lo,to:hi,at:pinned,metric,p:percentile,bucket,view,tail:tailIndex,step:ladderIndex}).toString();
  }
  function remember() {
    try { history.replaceState(null,'','#'+params()); } catch {}
  }
  // Keep counts until the last operation, including across workers and partial final buckets.
  function merge(hist, bins, scale = 1) {
    for (const [upper,n] of bins) hist.set(upper*scale,(hist.get(upper*scale)||0)+n);
  }
  function quantile(bins, count, q) {
    let rank = count - Math.floor(count * (10000 - Math.round(q*100)) / 10000);
    for (const [ns,n] of bins) if ((rank-=n)<=0) return ns;
    return null;
  }
  function finish(b) {
    b.bins = [...b.hist].sort((a,b) => a[0]-b[0]);
    delete b.hist;
    b.n = b.bins.reduce((n,bin) => n+bin[1],0);
    b.value = quantile(b.bins,b.n,percentile);
    return b;
  }
  function empty(i,t,end) {
    return {i,t,end,sent:0,errors:0,open:0,hist:new Map()};
  }
  function timeline(i) {
    const r = runs[i], total = empty(i,lo,hi);
    const points = Array.from({length:Math.ceil((hi-lo)/step)}, (_,j) => {
      const t = lo+j*step;
      return empty(i,t,Math.min(t+step,hi));
    });
    const at = t => points[Math.floor((t-lo)/step)];
    for (const c of r.counters) {
      if (c.second<lo || c.second>=hi) continue;
      const b = at(c.second);
      b.sent+=c.tx_orders;
      b.errors+=c.rx_rejects;
      b.open=c.inflight;
      b.present=true;
    }
    const sources = r.dma[metric] ? [r.dma[metric]] : r.workers.map(w => w.intervals_ns[metric]);
    for (const rows of sources) if (rows) {
      for (const [t,bins] of Object.entries(rows)) {
        if (+t>=lo && +t<hi) merge(at(+t).hist,bins);
      }
    }
    for (const b of points) {
      finish(b);
      const secs = Math.min(r.seconds,b.end)-b.t;
      b.rate = b.present && secs>0 ? b.sent/secs : null;
      total.sent+=b.sent; total.errors+=b.errors;
      if (b.present) { total.open=b.open; total.present=true; }
      else { b.sent=b.errors=b.open=null; }
      merge(total.hist,b.bins);
    }
    if(!total.present) total.sent=total.errors=total.open=null;
    total.rate = total.present && Math.min(r.seconds,hi)>lo ? total.sent/(Math.min(r.seconds,hi)-lo) : null;
    totals[i]=finish(total);
    return points;
  }
  function ladder(i) {
    const r=runs[i];
    return r.ladder.map((s,k) => {
      const b=empty(i,k,k+1);
      for (const w of r.workers) merge(b.hist,w.step_ack_us[k]||[],1000);
      return finish({...b,rate:s.achieved_rate,target:s.target_rate,sent:s.orders_sent,errors:s.rejects,
        first:s.first_sent_ms,verdict:s.verdict,open:s.drain?.open_orders ?? null,present:true});
    });
  }
  const delta = pair => pair[0]?.value!=null && pair[1]?.value>0 ? 100*(pair[0].value/pair[1].value-1) : null;
  function change(pair) {
    const d=delta(pair);
    return d==null?'':`<b class="${d>0?'bad':'good'}">${d>0?'+':''}${number(d)}% vs baseline</b>`;
  }
  function formatter(peak, smallest=peak) {
    const [scale,suffix]=[[1e9,'s'],[1e6,'ms'],[1e3,'µs'],[1,'ns']].find(([d])=>peak>=d)||[1,'ns'];
    const digits=scale===1 ? 0 : Math.max(peak/scale<10 ? 2 : peak/scale<100 ? 1 : 0,
      smallest>0 ? Math.ceil(Math.log10(scale/smallest)) : 0);
    return ns=>ns==null?'—':(ns/scale).toFixed(digits)+' '+suffix;
  }
  function selectedLadder() { return runs.some((r,i)=>r.ladder.length && visible & (1<<i)); }
  function rebuild() {
    drag=null;
    if (view==='delta') visible=3;
    if (view==='ladder') { metric='ack_service'; if(!selectedLadder()) visible=(1<<runs.length)-1; }
    selected=runs.map((_,i)=>i).filter(i=>visible & (1<<i));
    // Bound the number of SVG marks. Never decimate or average a set of quantiles.
    const minimum=Math.ceil((hi-lo)/600);
    step=Math.max(bucket, widths.find(b=>b>=minimum) || minimum);
    $('metric').value=metric; $('quantile').value=percentile; $('bucket').value=bucket;
    $('metric').disabled=view==='ladder';
    $('bucket').disabled=['tail','ladder'].includes(view);
    $('reset').disabled=(lo===0 && hi===duration)||view==='ladder';
    $('quantile').disabled=view==='tail';
    for (const btn of $('views').children) btn.setAttribute('aria-current',btn.value===view);
    for (const [i,btn] of [...$('runs').children].entries()) {
      btn.setAttribute('aria-pressed',selected.includes(i));
      btn.disabled=view==='delta'||runs.length===1;
    }
    totals=[];
    const lists = runs.map((_,i)=>{
      if (!selected.includes(i)) return [];
      if (view==='ladder') return ladder(i);
      const list=timeline(i), b=totals[i];
      return view==='tail' ? quantiles.map(q=>({...b,q,value:quantile(b.bins,b.n,q)})) : list;
    });
    groups=Array.from({length:Math.max(...lists.map(a=>a.length))},(_,k)=>lists.map(a=>a[k]));
    if (!state.has('at') && view==='time' && !groups[Math.floor((pinned-lo)/step)]?.some(b=>b?.n)) {
      const measured=groups.find(g=>g.some(b=>b?.n));
      if(measured)pinned=measured.find(Boolean).t;
    }
    state.set('at',String(pinned));
    const peak = groups.reduce((m,g)=>Math.max(m,...g.map(b=>b?.value||0)),0);
    const values=groups.flat().concat(totals).map(b=>b?.value).filter(n=>n>0);
    latency=formatter(peak,Math.min(...values));
    active=view==='tail'?tailIndex:view==='ladder'?Math.min(ladderIndex,groups.length-1):Math.floor((pinned-lo)/step);
    $('total').innerHTML=view==='ladder' ? 'Full run · Pooled Ack by send step · Capacity verdicts use the worst initiator.' :
      `<b id="range">${lo}–${hi} s · Pooled ${label(percentile)}</b>`+
      selected.map(i=>`<b style="color:${color(i)}">${name(i)} ${latency(totals[i].value)}</b>`).join('')+
      change(totals)+(view==='tail'?'':`<span>${step} s buckets</span>`);
    $('hint').textContent=({
      time:'Drag across time to zoom. Click to pin. Hover or use ← → to compare. Open is the last inflight count.',
      rate:'Each dot represents one time bucket. Click a dot to pin its interval, then select Timeline to zoom.',
      heat:'Darker cells have fewer samples. Hover to inspect the count in a latency band. Drag to zoom.',
      tail:'Percentiles use all timed samples in the selected range. Zoom in Timeline to change it.',
      delta:'Positive values show slower replies than the baseline. Gaps have no comparable samples. Drag to zoom.',
      ladder:'Each dot represents a send step. Hover to compare pooled latency, achieved rate and verdict.'
    })[view]+' Errors count FIX rejects. Timings exclude warmup. Sends include warmup.';
    if(view==='delta' && !groups.some(g=>delta(g)!=null)) $('hint').textContent='No matching buckets with samples in both runs. '+$('hint').textContent;
    if (!peak && !groups.some(g=>g.some(b=>b?.n))) $('hint').textContent='No timed samples for this metric in this range. '+$('hint').textContent;
    if (runs.length===1 && online) $('hint').textContent+=' Select a baseline to see regressions.';
    remember();
    draw();
  }
  function draw() {
    if (!groups?.length || !host.isConnected) return;
    const w=Math.max(plot.clientWidth,270), l=w<470?64:79, right=w-17, span=right-l;
    const scatter=view==='rate'||view==='ladder', timed=!scatter && view!=='tail';
    const h=view==='time'?395:view==='heat'?190*selected.length+35:275;
    const top=30, bottom=view==='time'?174:h-42;
    const cols=groups.flat().filter(Boolean);
    const peak=key=>cols.reduce((m,b)=>Math.max(m,b[key]||0),0)||1;
    const maxRate=peak('rate'), maxValue=peak('value')*1.05;
    const maxDelta=Math.max(1,...groups.map(g=>Math.abs(delta(g)||0)));
    const xTime=t=>l+(t-lo)*span/(hi-lo);
    const x=(k,b)=>scatter?l+span*b.rate/maxRate:view==='tail'?l+k*span/(quantiles.length-1):xTime((b.t+b.end)/2);
    const axis=(y1,y2,max,signed=false)=>v=>y2-(y2-y1)*(signed?(v/max+1)/2:v/max);
    const marks=[];
    const line=(a,b,c,d,col='var(--edge)')=>`<path d="M${a} ${b}L${c} ${d}" stroke="${col}" fill="none"/>`;
    const legend=(a,b,s,anchor='start',col='var(--dim)')=>`<text x="${a}" y="${b}" fill="${col}" text-anchor="${anchor}">${text(s)}</text>`;
    let svg='<g font-family="system-ui,sans-serif" font-size="11">';
    const layers = runs.map(()=>[]);
    function panel(title,key,y1,y2,ticks,format) {
      const signed=key==='delta', max=signed?maxDelta:key==='value'?maxValue:peak(key);
      const y=axis(y1,y2,max,signed);
      svg+=legend(l,y1-12,title,'start','var(--ink)');
      for(let k=0;k<=ticks;k++) {
        const val=(signed?2*k/ticks-1:k/ticks)*max,yy=y(val);
        svg+=line(l,yy,right,yy,signed && !val?'var(--dim)':undefined)+legend(l-6,yy+4,val?format(val):'0','end');
      }
      for(const i of signed?[0]:selected) {
        let d='', move=true, dots='', previous;
        groups.forEach((g,k)=>{
          const b=g[i], val=signed?delta(g):b?.[key];
          if(val==null||(!b.present && key!=='value' && !signed)|| (scatter && b.rate==null)) { move=true;return; }
          const a=x(k,b), c=y(val);
          const col=signed && val>0?'var(--bad)':signed?'var(--green)':color(i);
          const mark={x:a,y:c,i,k,col};
          if (!scatter && !signed && !move) mark.prev=previous;
          marks.push(mark);
          previous=mark;
          if (signed) {
            const bw=Math.max(1,(xTime(b.end)-xTime(b.t))*.78);
            dots+=`<rect x="${a-bw/2}" y="${Math.min(c,y(0))}" width="${bw}" height="${Math.max(1,Math.abs(c-y(0)))}" fill="${col}" opacity=".8"/>`;
          } else {
            if(!scatter) d+=(move?'M':'L')+a+' '+c;
            const low=key==='value' && b.n<10000/Math.max(1,10000-Math.round((b.q??percentile)*100)) && (b.q??percentile)<100;
            if(scatter||move||low||groups.length<=40)
              dots+=`<circle cx="${a}" cy="${c}" r="${scatter?3.6:low?3:2.3}" fill="${low?'var(--paper)':col}" stroke="${col}"/>`;
          }
          move=false;
        });
        layers[i].push((d?`<path d="${d}" fill="none" stroke="${color(i)}" stroke-linejoin="round" ${i?'stroke-dasharray="6 4"':''}/>`:'')+dots);
      }
    }
    bands=[];
    if(view==='heat') {
      const limits=cols.reduce(([min,max],b)=>b.n?[Math.min(min,b.bins[0][0]),Math.max(max,b.bins.at(-1)[0])]:[min,max],[Infinity,0]);
      const min=Math.max(1,Number.isFinite(limits[0])?limits[0]:1),max=Math.max(min*2,limits[1]+1);
      const size=Math.min(20,Math.ceil(Math.log2(max/min)*3)), ratio=(max/min)**(1/size);
      const edge=j=>min*ratio**j;
      const heatLabel=formatter(max,min);
      let peakCount=1;
      selected.forEach((i,row)=>{
        const y=top+190*row;
        const cells=[];
        groups.forEach((g,k)=>{
          const b=g[i], counts=Array(size).fill(0);
          for(const [ns,n] of b.bins) {
            const j=Math.min(size-1,Math.floor(Math.log(Math.max(min,ns)/min)/Math.log(ratio)));
            counts[j]+=n;
          }
          peakCount=Math.max(peakCount,...counts);
          cells.push(counts);
        });
        bands.push({i,y,cells,size,edge,heatLabel});
      });
      for(const {i,y,cells} of bands) {
        svg+=legend(l,y-12,name(i)+' · 1–'+number(peakCount)+' samples (log scale)','start',color(i));
        for(let j=0;j<=size;j+=Math.ceil(size/4)) {
          const yy=y+150-150*j/size;
          svg+=line(l,yy,right,yy)+legend(l-6,yy+4,heatLabel(edge(j)),'end');
        }
        cells.forEach((counts,k)=>counts.forEach((n,j)=>{
          if(!n)return;
          const b=groups[k][i], a=xTime(b.t), yy=y+150-150*(j+1)/size;
          layers[i].push(`<rect x="${a}" width="${xTime(b.end)-a}" y="${yy}" height="${150/size}" fill="${color(i)}" opacity="${.16+.84*Math.log1p(n)/Math.log1p(peakCount)}"/>`);
        }));
      }
    } else if(view==='delta') panel(label(percentile)+' change vs baseline','delta',top,bottom,4,n=>number(n)+'%');
    else {
      panel((view==='tail'?'Latency':label(percentile)+' latency')+' · '+titles[metric],'value',top,bottom,4,latency);
      if(view==='time') {
        const compact=n=>n>=1000?number(n/1000)+'k':number(n);
        panel('Orders / second','rate',207,259,2,compact);
        panel('Errors · FIX rejects','errors',290,318,1,compact);
        panel('Open orders','open',348,372,1,compact);
      }
    }
    const ticks=w<470?3:6;
    if (view==='tail') quantiles.forEach((q,k)=>{
      if (w>=470||k%2===0) svg+=legend(x(k),h-19,label(q),'middle');
    });
    else {
      const count=scatter?ticks:Math.min(ticks,hi-lo);
      for(let k=0;k<=count;k++){
        const val=scatter?maxRate*k/count:lo+Math.round((hi-lo)*k/count);
        svg+=legend(scatter?l+span*k/count:xTime(val),h-(scatter?23:5),number(val)+(scatter?'':' s'),k===count?'end':'middle');
      }
      if(scatter) svg+=legend(l+span/2,h-4,'Achieved orders / second','middle');
    }
    for(const i of selected)svg+=`<g id="series${i}" stroke-width="2">${layers[i].join('')}</g>`;
    if(!marks.length && view!=='heat')svg+=legend(l+span/2,top+35,view==='delta'?'No comparable samples':'No timed samples','middle','var(--ink)');
    plot.setAttribute('viewBox',`0 0 ${w} ${h}`);
    plot.setAttribute('aria-label',views[view]+' · '+titles[metric]);
    plot.style.height=h+'px';
    plot.innerHTML=svg+'</g><g id="cursor"></g>';
    const cursor=$('cursor');
    function locate(e) {
      const box=plot.getBoundingClientRect();
      const a=(e.clientX-box.left)*w/box.width,c=(e.clientY-box.top)*h/box.height;
      const t=Math.min(hi-1,Math.max(lo,Math.floor(lo+(a-l)*(hi-lo)/span)));
      let k=timed?Math.floor((t-lo)/step):view==='tail'?Math.min(6,Math.max(0,Math.round(6*(a-l)/span))):active;
      let dist=Infinity,i=null,band='';
      for (const m of marks) {
        if(!scatter && m.k!==k && m.prev?.k!==k)continue;
        let px=m.x,py=m.y;
        if(m.prev) {
          const dx=m.prev.x-m.x,dy=m.prev.y-m.y;
          const f=Math.max(0,Math.min(1,((a-m.x)*dx+(c-m.y)*dy)/(dx*dx+dy*dy)));
          px+=f*dx;py+=f*dy;
        }
        const d=(px-a)**2+(py-c)**2;
        if(d<dist){dist=d;i=m.i;if(scatter)k=m.k}
      }
      for(const b of bands)if(c>=b.y&&c<=b.y+150){
        i=b.i;
        const j=Math.min(b.size-1,Math.floor((b.y+150-c)*b.size/150));
        band=name(i)+' · '+number(b.cells[k][j])+' in '+b.heatLabel(b.edge(j))+' – '+b.heatLabel(b.edge(j+1));
      }
      return {k,t,i,band};
    }
    hit=locate;
    highlight=(k=active,i=null,band='',t=null)=>{
      const g=groups[k];
      if(!g)return;
      for(const j of selected) {
        const layer=$('series'+j);
        const on=i===j;
        layer.setAttribute('opacity',i==null||on?1:.25);
        layer.setAttribute('stroke-width',on?3.3:2);
        if(on && layer.nextSibling!==cursor)cursor.before(layer);
      }
      let overlay='';
      if(!scatter) {
        const a=x(k,g.find(Boolean));
        overlay+=line(a,top-5,a,h-21,'var(--dim)');
        if(drag!=null&&t!=null)overlay+=`<rect x="${xTime(Math.min(drag,t))}" y="20" width="${xTime(Math.max(drag,t)+1)-xTime(Math.min(drag,t))}" height="${h-40}" fill="var(--blue)" opacity=".16"/>`;
      }
      for(const m of marks)if(m.k===k)overlay+=`<circle cx="${m.x}" cy="${m.y}" r="${m.i===i?5.5:4}" fill="${m.col}" stroke="var(--paper)" stroke-width="1.7"/>`;
      cursor.innerHTML=overlay;
      detail(g,k,band);
    };
    highlight();
  }

  function detail(g,k,band) {
    const b=g.find(Boolean), q=b.q??percentile, ladder=view==='ladder';
    const title=ladder?'Step '+(k+1):b.t+'–'+b.end+' s';
    const low=q!==100&&g.some(d=>d?.n && d.n<10000/(10000-Math.round(q*100)));
    const rows=g.filter(Boolean).map(d=>{
      const cell=v=>v==null?'—':number(v);
      const utc=ladder?(d.first?new Date(d.first).toISOString():'—'):stamp(runs[d.i],d.t);
      const time=runs[d.i].sources ? runs[d.i].sources.map((node,j)=>'Node '+(j+1)+' · '+stamp(node,d.t)).join(' / ') : utc.replace('T',' ').replace('Z','')+(ladder?' · Target '+cell(d.target)+'/s · '+(d.verdict||''):'');
      return `<tr><td style="color:${color(d.i)}">${name(d.i)}<br><small>${text(time)}</small></td>
        <td><b>${latency(d.value)}</b></td><td>${cell(d.sent)}</td><td>${cell(d.n)}</td>
        <td class="${d.errors?'bad':''}">${cell(d.errors)}</td><td>${cell(d.open)}</td><td>${cell(d.rate)}</td></tr>`;
    });
    $('detail').innerHTML=`<div class="row"><b>${title}</b>${change(g)}${low?'<span class="bad">Low sample count for '+label(q)+'</span>':''}<small>${text(band)}</small></div>
      <table><thead><tr><th>${ladder?'First send (UTC)':'Start (UTC)'}</th><th>${label(q)}</th><th>Sent</th><th>Timed</th><th>Errors</th><th>Open</th><th>Orders/s</th></tr></thead><tbody>${rows.join('')}</tbody></table>`;
  }
  function download(data,ext,mime) {
    const a=document.createElement('a');
    a.href=URL.createObjectURL(data instanceof Blob?data:new Blob([data],{type:mime}));
    a.download='FIXTester-'+runs[0].id+'-'+view+'-'+metric+'.'+ext;
    a.click();
    setTimeout(()=>URL.revokeObjectURL(a.href),30000);
  }
  function image() {
    const copy=plot.cloneNode(true), w=plot.viewBox.baseVal.width, h=plot.viewBox.baseVal.height;
    const probe=document.createElement('span');
    section.append(probe);
    const lines=[views[view]+' · '+titles[metric]+' · '+(view==='ladder'?'All steps':lo+'–'+hi+' s'),
      ...selected.map(i=>name(i)+' · '+runs[i].name+' · '+stamp(runs[i],0))];
    const head=lines.length*19+9;
    const svg=`<svg xmlns="http://www.w3.org/2000/svg" width="${w}" height="${h+head}" viewBox="0 0 ${w} ${h+head}">
      <rect width="100%" height="100%" fill="var(--paper)"/>
      ${lines.map((s,k)=>`<text x="7" y="${16+k*19}" font-size="12" font-family="system-ui" fill="${k?color(selected[k-1]):'var(--ink)'}">${text(s)}</text>`).join('')}
      <g transform="translate(0 ${head})">${copy.innerHTML}</g></svg>`;
    const resolved=svg.replace(/var\(--[a-z]+\)/g,token=>{
      probe.style.color=token;
      return getComputedStyle(probe).color;
    });
    probe.remove();
    return resolved;
  }
  $('svg').onclick=()=>download(image(),'svg','image/svg+xml');
  $('png').onclick=async()=>{
    try {
      const img=new Image();
      img.src='data:image/svg+xml;charset=utf-8,'+encodeURIComponent(image());
      await img.decode();
      const canvas=document.createElement('canvas');
      canvas.width=img.width*2;canvas.height=img.height*2;
      canvas.getContext('2d').drawImage(img,0,0,canvas.width,canvas.height);
      canvas.toBlob(blob=>download(blob,'png','image/png'));
    } catch { $('status').textContent='Cannot create PNG. Use SVG.'; }
  };
  $('csv').onclick=()=>{
    if(view==='heat'){
      const cells=['run_id,metric,start_s,end_exclusive_s,start_utc,sent,timed,errors,lower_ns,upper_exclusive_ns,samples'];
      for (const {i,cells:matrix,edge} of bands) matrix.forEach((counts,k)=>counts.forEach((n,j)=>{
        if (!n)return;
        const b=groups[k][i],r=runs[i];
        cells.push([r.id,metric,b.t,b.end,stamp(r,b.t),b.sent,b.n,b.errors,j===0?0:edge(j),edge(j+1),n].join(','));
      }));
      download(cells.join('\r\n'),'csv','text/csv');
      return;
    }
    const lines=['run_id,metric,step,start_s,end_exclusive_s,start_utc,sent,timed,errors,open,orders_per_sec,percentile,latency_ns,change_pct'];
    for(const g of groups)for(const b of g.filter(Boolean)){
      const r=runs[b.i];
      lines.push([r.id,metric,...(view==='ladder'?[b.t+1,'','',b.first?new Date(b.first).toISOString():'']:['',b.t,b.end,stamp(r,b.t)]),
        b.sent,b.n,b.errors,b.open,b.rate,b.q??percentile,b.value,b.i===0?delta(g):null].join(','));
    }
    download(lines.join('\r\n'),'csv','text/csv');
  };
  $('raw').onclick=()=>{
    const samples=selected.map(i=>{
      const r=runs[i];
      const workers=r.workers.map(w=>{
        if(view==='ladder')return {profile_id:w.profile_id,step_ack_us:w.step_ack_us};
        const bins=w.intervals_ns[metric];
        return {node:w.node,profile_id:w.profile_id,intervals_ns:subset(bins)};
      });
      return {run_id:r.id,origin_ms:r.origin_ms,seconds:r.seconds,sources:r.sources,workers,
        dma_ns:subset(r.dma[metric]),counters:view==='ladder'?r.ladder:r.counters.filter(p=>p.second>=lo&&p.second<hi)};
    });
    function subset(series) {
      return series && Object.fromEntries(Object.entries(series).filter(([t])=>+t>=lo&&+t<hi));
    }
    download(JSON.stringify({metric,view:params(),bins:['inclusive_upper_bound','count'],runs:samples}),'json','application/json');
  };
  $('save').onclick=()=>saveView(runs,params());
  function saveView(dataRuns,settings) {
    const data=JSON.stringify(dataRuns).replaceAll('<','\\u003c');
    const html='<!doctype html><html lang="en"><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">'+
      '<title>FIXTester latency analysis</title><body style="background:#0b0d0e;max-width:1180px;margin:16px auto"><div id="charts"></div><script>'+
      benchmarkCharts.toString()+'\nbenchmarkCharts(document.getElementById("charts"),'+data+','+JSON.stringify(settings)+');<\/script></body></html>';
    download(html,'html','text/html');
  };
  // Local files never go to the server. Copy only measured numeric fields into the shared report.
  async function poolNodes(files) {
    const counters=new Map(), workers=[], sources=[], dma={}, ids=new Set();
    let seconds=0, schedule, warmup;
    const valid=(n,max=Number.MAX_SAFE_INTEGER)=>Number.isSafeInteger(n)&&n>=0&&n<=max;
    function add(a,b) {
      if(!valid(b)||!valid(a+b))throw Error('Invalid sample or counter.');
      return a+b;
    }
    function series(input,out={}) {
      for(const key of Object.keys(titles)) {
        if(!input?.[key])continue;
        const byTime=out[key]??={};
        for(const [sec,bins] of Object.entries(input[key])) {
          if(!valid(+sec,8640000)||String(+sec)!==sec)throw Error('Invalid interval.');
          const dest=byTime[sec]??=[];
          for(const [ns,n] of bins) {
            if(!valid(ns)||!valid(n)||!n)throw Error('Invalid histogram bin.');
            dest.push([ns,n]);
          }
        }
      }
      return out;
    }
    for(const file of files) {
      const {report:r,measurements:m}=JSON.parse(await file.text());
      if(m?.version!==2||!r?.time_series?.length||m.run_id!==r.id||!/^run-[0-9]+-[0-9]+$/.test(r.id)||
        !valid(r.series_origin_ms,8e15)||!(r.series_secs>0&&Number.isFinite(r.series_secs))) {
        throw Error('Choose full version 2 Raw JSON reports, one per generator.');
      }
      if(ids.has(r.id))throw Error('Duplicate run ID. Choose each generator once.');
      ids.add(r.id);
      const key=JSON.stringify([r.config.schedule,r.config.dma,r.config.warmup_secs]);
      if(schedule && schedule!==key)throw Error('Schedules, DMA mode and warmup must match.');
      schedule=key;
      warmup=Number(r.config.warmup_secs);
      sources.push({run_id:r.id,origin_ms:r.series_origin_ms});
      seconds=Math.max(seconds,r.series_secs);
      for(const c of r.time_series) {
        const t=c.second;
        if(!valid(t,8640000))throw Error('Invalid second.');
        const b=counters.get(t)||{second:t,tx_orders:0,rx_rejects:0,inflight:0};
        for(const field of ['tx_orders','rx_rejects','inflight'])b[field]=add(b[field],c[field]);
        counters.set(t,b);
      }
      for(const w of m.initiators) {
        workers.push({node:r.id,profile_id:Number(w.profile_id),intervals_ns:series(w.intervals_ns)});
      }
      series(m.dma_intervals_ns,dma);
    }
    const run={id:'pool-'+sources[0].run_id,name:files.length+' nodes · elapsed time',sources,
      origin_ms:sources[0].origin_ms,seconds,warmup,workers,dma,ladder:[],
      counters:[...counters.values()].sort((a,b)=>a.second-b.second)};
    saveView([run],'');
  }
  $('pool').onclick=()=>$('files').click();
  $('files').onchange=async e=>{
    const files=Array.from(e.target.files);
    e.target.value='';
    if(files.length<2){$('status').textContent='Choose at least two full Raw JSON files.';return}
    try{
      await poolNodes(files);
      $('status').textContent='Saved pooled HTML. Node intervals align by elapsed second.';
    }catch(err){$('status').textContent='Cannot pool nodes. '+err.message}
  };
  $('save').title='Include all chart data for both selected runs, including hidden series.';
  $('link').hidden=!online;
  $('link').onclick=async()=>{
    const link=location.origin+location.pathname+'#'+params();
    try{await navigator.clipboard.writeText(link);$('status').textContent='Link copied. Recipients need access to these saved runs.';}
    catch{$('status').textContent=link}
  };
  for(const [i,r] of runs.entries()) {
    const button=document.createElement('button');
    button.style.color=color(i);
    button.textContent=(i?'┄ ':'━ ')+name(i)+' · '+r.name;
    button.title=stamp(r,0)+' · '+r.id+' · Warmup '+r.warmup+' s';
    button.onpointerenter=()=>{if(selected.includes(i)&&view!=='delta')highlight(active,i)};
    button.onpointerleave=()=>highlight();
    button.onclick=()=>{if(visible^(1<<i)){visible^=1<<i;rebuild()}};
    $('runs').append(button);
  }
  for(const [key,title] of Object.entries(views)) {
    const button=document.createElement('button');
    button.value=key;button.textContent=title;
    button.onclick=()=>{view=key;rebuild()};
    $('views').append(button);
  }
  $('metric').onchange=e=>{metric=e.target.value;rebuild()};
  $('quantile').onchange=e=>{percentile=+e.target.value;rebuild()};
  $('bucket').onchange=e=>{bucket=+e.target.value;rebuild()};
  $('reset').onclick=()=>{lo=0;hi=duration;rebuild()};
  $('expand').hidden=!section.requestFullscreen;
  $('expand').onclick=async()=>{
    try {
      if(document.fullscreenElement)await document.exitFullscreen();
      else await section.requestFullscreen();
    } catch {$('status').textContent='Full screen is unavailable. Use Save view as HTML.'}
  };
  section.onfullscreenchange=()=>{$('expand').textContent=document.fullscreenElement?'Exit full screen':'Expand'};
  function pin(k) {
    if(view==='tail')tailIndex=k;
    else if(view==='ladder')ladderIndex=k;
    else pinned=groups[k].find(Boolean).t;
    active=k;highlight();remember();
  }
  plot.onpointermove=e=>{
    const {k,i,t,band}=hit(e);
    highlight(k,i,band,t);
  };
  plot.onpointerdown=e=>{
    if(e.button!==0)return;
    plot.setPointerCapture(e.pointerId);
    if(['time','heat','delta'].includes(view))drag=hit(e).t;
  };
  plot.onpointerup=e=>{
    const {k,t}=hit(e);
    if(drag!=null && drag!==t) {
      lo=Math.min(drag,t);hi=Math.max(drag,t)+1;pinned=lo;bucket=0;
      rebuild();
    }else{drag=null;pin(k)}
  };
  plot.onpointerleave=()=>{if(drag==null)highlight()};
  plot.onpointercancel=()=>{drag=null;highlight()};
  plot.onkeydown=e=>{
    if(e.key==='ArrowLeft'||e.key==='ArrowRight'){
      e.preventDefault();
      pin(Math.max(0,Math.min(groups.length-1,active+(e.key==='ArrowLeft'?-1:1))));
    }else if(e.key==='Escape')$('reset').click();
  };
  const observer=new ResizeObserver(draw);
  observer.observe(section);
  rebuild();
  return ()=>observer.disconnect();
}
