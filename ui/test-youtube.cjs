// Offline regressions for the exact embedded YouTube module. No account/cookies.
const fs=require('node:fs'),path=require('node:path'),assert=require('node:assert/strict');
const {chromium}=require(process.env.PLAYWRIGHT_MODULE||'playwright');
const source=fs.readFileSync(path.join(__dirname,'../src/adblock.rs'),'utf8');
const script=source.match(/pub const YOUTUBE_SCRIPT: &str = r#"([\s\S]*?)"#;/)[1];
let count=0;const check=(value,label)=>{assert.ok(value,label);count++;};
(async()=>{
 const browser=await chromium.launch({channel:'msedge',headless:true});
 try{
  const context=await browser.newContext();
  await context.addCookies([{name:'fixture_session',value:'offline-only',url:'https://www.youtube.com',httpOnly:true,secure:true}]);
  await context.route(/^https:\/\/([\w-]+\.)?(youtube\.com|youtube-nocookie\.com)\//,async route=>{
   const url=new URL(route.request().url());
   if(url.pathname.includes('/youtubei/') || url.pathname==='/playlist'){
    const player={adPlacements:[1],playerAds:[2],adSlots:[3],videoDetails:{title:'Real content'},streamingData:{formats:[{url:'https://media.example/content'}]},captions:{tracks:['unchanged']},playabilityStatus:{status:'OK'}};
    const fixture=url.searchParams.get('fixture');
    const body=fixture==='broken'?'{broken':JSON.stringify(fixture==='array'?[{playerResponse:player}]:fixture==='prefetch'?{endpoint:{watchEndpoint:{unserializedPrefetchData:{playerResponse:player}}}}:fixture==='shorts'?{entries:[{command:{reelWatchEndpoint:{videoId:'content'}}},{command:{reelWatchEndpoint:{adClientParams:{isAd:true}}}}]}:player);
    const headers=await route.request().allHeaders();
    return route.fulfill({contentType:'application/json',headers:{'x-fixture':'native','x-fixture-cookie':headers.cookie||'','x-fixture-referrer':headers.referer||''},body});
   }
   return route.fulfill({contentType:'text/html',body:`<!doctype html><style>[hidden]{display:none!important}#backdrop{position:fixed;inset:0;background:#0005;z-index:999}tp-yt-paper-dialog{position:fixed;z-index:1000}</style><body style="overflow:hidden"><button id="target" onclick="window.clicked=true">Page control</button><div class="html5-video-player"><video></video><button class="ytp-skip-ad-button-v2" onclick="window.skips=(window.skips||0)+1">Skip</button></div><tp-yt-iron-overlay-backdrop id="backdrop" opened></tp-yt-iron-overlay-backdrop><tp-yt-paper-dialog id="enforcement" opened><ytd-enforcement-message-view-model>Ad blocker warning</ytd-enforcement-message-view-model></tp-yt-paper-dialog><script>const d=document.getElementById('enforcement');d.opened=true;d.close=()=>{d.opened=false;d.removeAttribute('opened');d.hidden=true;document.getElementById('backdrop').hidden=true;document.body.style.overflow='';};<\/script>`});
  });
  const page=await context.newPage();await page.addInitScript(()=>{window.originalFetch=window.fetch;window.originalXHR=window.XMLHttpRequest;window.originalResponse=window.Response;window.originalJson=Response.prototype.json;window.originalText=Response.prototype.text;});await page.addInitScript(script);await page.goto('https://www.youtube.com/watch?v=fixture');
  await page.waitForFunction(()=>document.getElementById('enforcement')?.opened===false);
  check(await page.locator('#backdrop').isHidden(),'framework close releases the blocking backdrop');
  await page.locator('#target').click({timeout:2000});check(await page.evaluate(()=>window.clicked),'page controls remain clickable after enforcement dialog closes');
  check(await page.evaluate(()=>document.body.style.overflow===''),'modal scroll lock is released by the framework');
  check(await page.evaluate(()=>window.fetch===window.originalFetch),'native fetch identity and Response metadata are preserved');
  const response=await page.evaluate(async()=>{const r=await fetch('/youtubei/v1/player');const clone=r.clone();const data=await r.json();const copied=await clone.json();return {url:r.url,status:r.status,data,copied};});
  check(response.url==='https://www.youtube.com/youtubei/v1/player'&&response.status===200,'player response retains native URL/status');
  check(!response.data.adPlacements&&!response.data.playerAds&&!response.data.adSlots,'JSON response strips player ad fields');
  check(response.data.streamingData.formats[0].url==='https://media.example/content','real video stream remains intact');
  check(!response.copied.adPlacements,'cloned response is covered without replacing Response objects');
  const xhr=await page.evaluate(()=>new Promise(resolve=>{const x=new XMLHttpRequest();x.open('GET','/youtubei/v1/player');x.responseType='json';x.onload=()=>resolve(x.response);x.send();}));
  check(!xhr.playerAds&&!!xhr.streamingData,'native JSON XHR is covered');
  check(await page.evaluate(async()=>{const r=await fetch(new Request(location.origin+'/youtubei/v1/player',{credentials:'include',referrer:location.href}));return r.headers.get('x-fixture-cookie')==='fixture_session=offline-only'&&r.headers.get('x-fixture-referrer')===location.href;}),'native Request credentials, HttpOnly cookies and referrer survive interception');
  check(await page.evaluate(()=>XMLHttpRequest===originalXHR&&Response===originalResponse&&Response.prototype.json.name===originalJson.name&&Response.prototype.json.length===originalJson.length&&/\[native code\]/.test(Function.prototype.toString.call(Response.prototype.text))),'XHR/Response constructors and proxied method reflection stay native-looking');
  const text=await page.evaluate(async()=>{const r=await fetch('/youtubei/v1/next');const clone=r.clone();const raw=await r.text();let twice=false;try{await r.text();}catch(e){twice=e instanceof TypeError;}return {data:JSON.parse(raw),copied:JSON.parse(await clone.text()),used:r.bodyUsed,twice,header:r.headers.get('x-fixture'),native:r instanceof Response};});
  check(!text.data.adSlots&&!text.copied.adSlots&&text.used&&text.twice&&text.header==='native'&&text.native,'text response pruning preserves cloning, headers, instanceof and single-consumption errors');
  const rawXHR=await page.evaluate(()=>new Promise(resolve=>{const x=new XMLHttpRequest();x.open('GET','/youtubei/v1/player');x.onload=()=>resolve({text:x.responseText,response:x.response});x.send();}));
  check(!JSON.parse(rawXHR.text).adPlacements&&!JSON.parse(rawXHR.response).adSlots,'default/text XHR covers both getters');
  const envelopes=await page.evaluate(async()=>{
   const load=async url=>(await fetch(url)).json();
   return {array:await load('/youtubei/v1/player?fixture=array'),prefetch:await load('/youtubei/v1/navigation/resolve_url?fixture=prefetch'),shorts:await load('/youtubei/v1/reel/reel_watch_sequence?fixture=shorts'),broken:await (await fetch('/youtubei/v1/player?fixture=broken')).text()};
  });
  check(!envelopes.array[0].playerResponse.adSlots&&!envelopes.prefetch.endpoint.watchEndpoint.unserializedPrefetchData.playerResponse.playerAds,'array and prefetched player envelopes are pruned');
  check(envelopes.shorts.entries.length===1&&envelopes.shorts.entries[0].command.reelWatchEndpoint.videoId==='content','Shorts keeps real entries and removes explicit ad entries');
  check(envelopes.broken==='{broken','malformed responses fail open');
  check(await page.evaluate(async()=>{const r=new Response('{"adPlacements":[1]}');return (await r.text())==='{"adPlacements":[1]}';}),'unrelated/constructed text responses remain byte-identical');
  check(await page.evaluate(()=>{const data={videoDetails:{title:'Premium',isLive:true},streamingData:{hlsManifestUrl:'signed-url'},captions:{tracks:[1]},playabilityStatus:{status:'LOGIN_REQUIRED'}};ytInitialPlayerResponse=data;return ytInitialPlayerResponse===data&&data.playabilityStatus.status==='LOGIN_REQUIRED'&&data.streamingData.hlsManifestUrl==='signed-url';}),'initial setters preserve live streams, captions, auth and object identity');
  await page.evaluate(()=>{const v=document.querySelector('video');window.position=0;Object.defineProperty(v,'duration',{configurable:true,get:()=>30});Object.defineProperty(v,'currentTime',{configurable:true,get:()=>window.position,set:t=>window.position=t});v.muted=false;document.querySelector('.html5-video-player').classList.add('ad-showing');});
  await page.waitForFunction(()=>window.position===30);check(await page.locator('video').evaluate(v=>v.muted),'ad media is temporarily muted');
  check(await page.evaluate(()=>window.skips>0),'current skip-button selector is activated');
  await page.evaluate(()=>document.querySelector('.html5-video-player').classList.remove('ad-showing'));await page.waitForFunction(()=>!document.querySelector('video').muted);check(true,'original audio state returns after the ad');
  await page.evaluate(()=>{
   const p=document.querySelector('.html5-video-player');
   window.playerFixture={videoDetails:{videoId:'real'},playabilityStatus:{status:'OK'}};
   p.getPlayerResponse=()=>window.playerFixture;p.getProgressState=()=>({current:12,duration:30});
   p.getStatsForNerds=()=>({debug_info:window.stats||'content'});p.seekTo=t=>window.ssapSeek=t;
   p.loadVideoById=(id,start)=>{window.reloads=(window.reloads||0)+1;window.start=start;const request={videoId:id,context:{client:{clientName:'WEB',clientScreen:'WATCH'}},playbackContext:{contentPlaybackContext:{}}};window.retryRequest=JSON.parse(JSON.stringify(request));window.originalScreen=request.context.client.clientScreen;};
  });
  await page.waitForTimeout(600);check(await page.evaluate(()=>!window.ssapSeek),'ordinary content never seeks based on duration alone');
  await page.evaluate(()=>window.stats='SSAP, AD, stitched');await page.waitForFunction(()=>window.ssapSeek===30);check(true,'explicit SSAP ad diagnostic skips the ad clip');
  await page.evaluate(()=>{window.ssapSeek=0;window.playerFixture.videoDetails.isLive=true;});await page.waitForTimeout(600);check(await page.evaluate(()=>window.ssapSeek===0),'finite live DVR is never treated as an SSAP ad clip');
  await page.evaluate(()=>{window.playerFixture.videoDetails.isLive=false;window.ytInitialData={topbar:{desktopTopbarRenderer:{logo:{topbarLogoRenderer:{iconImage:{iconType:'YOUTUBE_PREMIUM_LOGO'}}}}}};});await page.waitForTimeout(600);check(await page.evaluate(()=>window.ssapSeek===0),'Premium leaves playback untouched');
  await page.evaluate(()=>{window.ytInitialData={};window.stats='content';window.playerFixture.playabilityStatus={status:'UNPLAYABLE',errorScreen:{playerErrorMessageRenderer:{subreason:{runs:[{navigationEndpoint:{commandMetadata:{webCommandMetadata:{webPageType:'WEB_PAGE_TYPE_UNKNOWN',url:'https://support.google.com/youtube/answer/3037019'}}}}]}}}};});
  await page.waitForFunction(()=>window.reloads===1);await page.waitForTimeout(1100);
  check(await page.evaluate(()=>window.reloads===1&&window.start===12&&window.retryRequest.context.client.clientScreen==='CHANNEL'&&window.originalScreen==='WATCH'),'explicit anti-adblock retry is bounded, resumes position and never mutates caller data');
  await page.evaluate(()=>{window.playerFixture.videoDetails.videoId='age';window.playerFixture.playabilityStatus={status:'LOGIN_REQUIRED'};});await page.waitForTimeout(600);check(await page.evaluate(()=>window.reloads===1),'login/age failures are never rewritten or retried');
  await page.evaluate(()=>{const v=document.querySelector('video');Object.defineProperty(v,'duration',{configurable:true,get:()=>Infinity});window.position=0;document.querySelector('.html5-video-player').classList.add('ad-showing');});await page.waitForTimeout(600);check(await page.evaluate(()=>window.position===0),'live/infinite streams are not sought to Infinity');
  await page.evaluate(script);check(await page.locator('#__sqYtStyle').count()===1,'reinstallation does not accumulate styles or workers');
  await page.evaluate(()=>window.__sqYt.setEnabled(false));check(await page.locator('#__sqYtStyle').count()===0,'disabling removes cosmetic rules');
  check(await page.locator('video').evaluate(v=>!v.muted),'disabling restores the prior mute state');
  const off=await page.evaluate(async()=>{const r=await fetch('/youtubei/v1/player');return r.json();});check(!!off.adPlacements&&!!off.playerAds,'disabled module leaves future player data unchanged');
  await page.evaluate(()=>{const d=document.createElement('tp-yt-paper-dialog');d.id='legitimate';d.setAttribute('opened','');d.opened=true;d.textContent='Account settings';d.close=()=>window.unwantedClose=true;document.body.append(d);window.__sqYt.setEnabled(true);});await page.waitForTimeout(600);
  check(await page.locator('#legitimate').isVisible()&&await page.evaluate(()=>!window.unwantedClose),'unrelated account/dialog overlays are preserved');
  for(const url of ['https://www.youtube-nocookie.com/embed/fixture','https://m.youtube.com/shorts/fixture']){
   const embedded=await context.newPage();await embedded.addInitScript(script);await embedded.goto(url);
   check(await embedded.evaluate(()=>!!window.__sqYt),'module installs in nocookie embeds/mobile Shorts');
   check(await embedded.evaluate(async()=>!(await (await fetch('/youtubei/v1/player')).json()).adSlots),'embed/mobile player responses are covered');
   await embedded.close();
  }
  await context.close();console.log(`PASS: ${count} YouTube modal, playback and toggle regressions (offline fixtures)`);
 }finally{await browser.close();}
})().catch(error=>{console.error(error);process.exitCode=1;});
