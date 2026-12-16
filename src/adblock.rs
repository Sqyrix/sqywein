//! Reklam ve izleyici engelleyici.
//!
//! - Ağ: Brave'in `adblock` motoru, uBlock Origin'in kullandığı listelerle. Her
//!   istek (iframe ve worker'lar dahil) sayfaya gitmeden kontrol edilir.
//! - Kozmetik: siteye özel gizleme kuralları belge oluşurken, genel kurallar
//!   sayfadaki sınıf/kimlik adlarına göre sonradan eklenir.
//! - YouTube: reklamlar aynı alan adından geldiği için ağ engeli yetmez; kendi
//!   modülümüz oynatıcı yanıtlarındaki reklam alanlarını budar.
//!
//! Derlenmiş motor diske yazılır; açılışta milisaniyeler içinde yüklenir.
//! Listeler haftada bir arka planda yenilenir.

use crate::{net, state};
use adblock::{
    lists::{FilterSet, ParseOptions},
    request::Request,
    resources::PermissionMask,
};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    path::PathBuf,
    time::{Duration, SystemTime},
};

/// (ad, adres, uBlock'un kendi listesi mi)
const LISTS: &[(&str, &str, bool)] = &[
    ("easylist", "https://easylist.to/easylist/easylist.txt", false),
    ("easyprivacy", "https://easylist.to/easylist/easyprivacy.txt", false),
    ("ubo-filters", "https://ublockorigin.github.io/uAssets/filters/filters.txt", true),
    ("ubo-privacy", "https://ublockorigin.github.io/uAssets/filters/privacy.txt", true),
    ("ubo-unbreak", "https://ublockorigin.github.io/uAssets/filters/unbreak.txt", true),
    ("ubo-quick-fixes", "https://ublockorigin.github.io/uAssets/filters/quick-fixes.txt", true),
    ("ubo-badware", "https://ublockorigin.github.io/uAssets/filters/badware.txt", true),
    // Türk siteleri için bölgesel liste (uBlock da Türkçe kullanıcılara bölgesel liste ekler).
    ("adguard-turkish", "https://filters.adtidy.org/extension/ublock/filters/13.txt", false),
];

/// "Tam" modda eklenen listeler: çerez uyarıları ve benzeri rahatsız edici öğeler.
const ANNOYANCE_LISTS: &[(&str, &str, bool)] = &[
    ("easylist-cookie", "https://secure.fanboy.co.nz/fanboy-cookiemonster.txt", false),
    ("ubo-cookies", "https://ublockorigin.github.io/uAssets/filters/annoyances-cookies.txt", true),
];

/// Filtreleme modları.
pub const OFF: u8 = 0;
/// Yalnızca ağ istekleri (reklam ve izleyici sunucuları).
#[allow(dead_code)] // Ayarlar sayfası bu değeri sayı olarak gönderir.
pub const BASIC: u8 = 1;
/// İstekler + reklam kutularını gizleme + YouTube modülü.
pub const OPTIMAL: u8 = 2;
/// İdeal + çerez uyarıları ve rahatsız edici öğeler.
pub const COMPLETE: u8 = 3;


pub use adblock::Engine as AdEngine;
pub type Engine = AdEngine;

/// YouTube modülü yalnızca modu "İdeal" ve üstü olan sitelerde çalışır.
/// `default_on`: varsayılan mod İdeal ve üstü mü; `off`/`on`: siteye özel istisnalar.
pub fn youtube_script(default_on: bool, off: &[String], on: &[String]) -> String {
    let list = |v: &[String]| serde_json::to_string(v).unwrap_or_else(|_| "[]".into());
    let (off, on) = (list(off), list(on));
    format!(
        "(()=>{{const h=location.hostname.replace(/^(www|m)\\./,'');\
         const enabled=({on}.includes(h)||({default_on}&&!{off}.includes(h)));window.__sqYt?.setEnabled?.(enabled);if(!enabled)return;{YOUTUBE_SCRIPT}}})();"
    )
}

/// Son güncellemeden bu yana: "bugün", "3 gün önce".
pub fn updated_label() -> String {
    match last_updated().and_then(|t| SystemTime::now().duration_since(t).ok()) {
        None => String::new(),
        Some(d) => match d.as_secs() / 86_400 {
            0 => "bugün".into(),
            1 => "dün".into(),
            n => format!("{n} gün önce"),
        },
    }
}

const UPDATE_EVERY: Duration = Duration::from_secs(7 * 24 * 3600);

thread_local! {
    static ENGINE: RefCell<Option<Engine>> = const { RefCell::new(None) };
    static ANNOY: RefCell<Option<Engine>> = const { RefCell::new(None) };
    static ENABLED: RefCell<bool> = const { RefCell::new(true) };
    static DEFAULT_LEVEL: RefCell<u8> = const { RefCell::new(OPTIMAL) };
    /// Sekme kimliği → sayfanın adresi (üçüncü taraf hesabı için).
    static PAGES: RefCell<HashMap<u32, String>> = RefCell::new(HashMap::new());
    /// Sekme kimliği → bu sayfada engellenen istek sayısı.
    static BLOCKED: RefCell<HashMap<u32, u32>> = RefCell::new(HashMap::new());
    /// Gizlilik raporu için: son okumadan beri engellenenler.
    static TOTAL: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Site → kullanıcının seçtiği mod.
    static SITE_LEVELS: RefCell<HashMap<String, u8>> = RefCell::new(HashMap::new());
}

fn dir() -> PathBuf {
    state::root().join("adblock")
}

fn engine_file() -> PathBuf {
    dir().join("engine.bin")
}

fn annoy_file() -> PathBuf {
    dir().join("annoyances.bin")
}

pub fn set_enabled(on: bool) {
    ENABLED.with(|e| *e.borrow_mut() = on);
}

pub fn set_levels(default: u8, sites: impl IntoIterator<Item = (String, u8)>) {
    DEFAULT_LEVEL.with(|d| *d.borrow_mut() = default.min(COMPLETE));
    SITE_LEVELS.with(|m| *m.borrow_mut() = sites.into_iter().collect());
}

pub fn release() {
    ENGINE.with(|e| *e.borrow_mut() = None);
    ANNOY.with(|e| *e.borrow_mut() = None);
}

pub fn is_ready() -> bool {
    ENGINE.with(|e| e.borrow().is_some())
}

pub fn install(engine: Engine, annoyances: Option<Engine>) {
    ENGINE.with(|e| *e.borrow_mut() = Some(engine));
    ANNOY.with(|e| *e.borrow_mut() = annoyances);
}

/// Sekmenin ana sayfası değişti: sayaç sıfırlanır.
pub fn set_page(tab: u32, url: &str) {
    PAGES.with(|p| p.borrow_mut().insert(tab, url.to_string()));
    BLOCKED.with(|b| b.borrow_mut().remove(&tab));
}

pub fn page(tab: u32) -> String {
    PAGES.with(|p| p.borrow().get(&tab).cloned().unwrap_or_default())
}

pub fn forget(tab: u32) {
    PAGES.with(|p| p.borrow_mut().remove(&tab));
    BLOCKED.with(|b| b.borrow_mut().remove(&tab));
}

/// Son çağrıdan beri engellenen istek sayısı (sıfırlanır).
pub fn take_total() -> u64 {
    TOTAL.with(|t| t.replace(0))
}

pub fn blocked_count(tab: u32) -> u32 {
    BLOCKED.with(|b| b.borrow().get(&tab).copied().unwrap_or(0))
}

fn host_of(url: &str) -> &str {
    crate::url::host(url)
}

/// Sitenin seçili modu (siteye özel seçim yoksa varsayılan).
pub fn site_level(host: &str) -> u8 {
    SITE_LEVELS
        .with(|m| m.borrow().get(host).copied())
        .unwrap_or_else(|| DEFAULT_LEVEL.with(|d| *d.borrow()))
}

/// Bu sayfada geçerli olan mod; engelleyici kapalıysa ya da iç sayfaysa `OFF`.
pub fn level_for(page_url: &str) -> u8 {
    if !ENABLED.with(|e| *e.borrow()) || page_url.is_empty() || crate::url::is_internal(page_url) || !page_url.starts_with("http") {
        return OFF;
    }
    site_level(host_of(page_url))
}

fn check(engine: &RefCell<Option<Engine>>, req: &Request) -> bool {
    engine.borrow().as_ref().is_some_and(|e| {
        if !e.check_network_request(req).should_block() { return false; }
        if !is_playback_request(&req.url, &req.request_type) { return true; }
        // Generic URL patterns ("/tracking/", "banner", etc.) also match signed
        // CDN media URLs. Keep dedicated ad-host blocks, but do not turn an
        // otherwise valid playlist/segment into a synthetic 403 without CORS.
        // Do not infer media from the query: ?file=movie.m3u8 can be a script.
        let Some(authority) = req.url.find("://").map(|i| i + 3) else { return true };
        let end = req.url[authority..].find('/').map_or(req.url.len(), |i| authority + i);
        let host_url = format!("{}/", &req.url[..end]);
        if let Ok(mut parsed) = Request::new(&host_url, &host_url, "media", "get") {
            // Rebuild tokens as well, preserving the initiating site's party
            // and domain information for domain-scoped ad-host rules.
            parsed.request_type = req.request_type.clone();
            parsed.source_hostname_hashes = req.source_hostname_hashes.clone();
            parsed.is_third_party = req.is_third_party;
            return e.check_network_request(&parsed).should_block();
        }
        true
    })
}

fn is_playback_request(url: &str, kind: &adblock::request::RequestType) -> bool {
    use adblock::request::RequestType;
    if !matches!(kind, RequestType::Media | RequestType::Xmlhttprequest | RequestType::Other) { return false; }
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let path = path.split_once("://").and_then(|(_, s)| s.find('/').map(|i| &s[i..])).unwrap_or("");
    // Explicit ad paths still go through the full filter engine.
    if path.split('/').any(|s| ["ad", "ads", "pagead", "adserver", "vast", "vmap"].iter().any(|ad| s.eq_ignore_ascii_case(ad))) { return false; }
    matches!(kind, RequestType::Media) || path.rsplit('.').next().is_some_and(|ext|
        ["m3u8", "m3u", "mpd", "ts", "m4s", "mp4", "m4a", "aac", "webm", "cmfv", "cmfa"].iter().any(|e| ext.eq_ignore_ascii_case(e)))
}

/// İstek engellenmeli mi? `kind`: adblock istek türü ("script", "image", ...).
pub fn should_block(tab: u32, url: &str, kind: &str) -> bool {
    PAGES.with(|pages| {
    let pages = pages.borrow();
    let page = pages.get(&tab).map(String::as_str).unwrap_or_default();
    let level = level_for(page);
    if level == OFF || url == page || !url.starts_with("http") || crate::compat::verification_resource(url,page) {
        return false;
    }
    let Ok(req) = Request::new(url, page, kind, "get") else { return false };
    let block = ENGINE.with(|e| check(e, &req)) || (level >= COMPLETE && ANNOY.with(|e| check(e, &req)));
    if block {
        BLOCKED.with(|b| *b.borrow_mut().entry(tab).or_insert(0) += 1);
        TOTAL.with(|t| t.set(t.get() + 1));
        if crate::log::enabled() {
            crate::log::line(&format!("ENGEL #{tab} {kind} {url}"));
        }
    }
    block
    })
}

/// Siteye özel kozmetik kurallar: (belge oluşurken çalışacak betik, genel kurallar istenmeli mi, istisnalar).
pub fn page_resources(url: &str) -> Option<(String, bool, HashSet<String>)> {
    let level = level_for(url);
    if level < OPTIMAL {
        return None;
    }
    let main = ENGINE.with(|e| e.borrow().as_ref().map(|e| e.url_cosmetic_resources(url)))?;
    let mut hide: Vec<String> = main.hide_selectors.into_iter().collect();
    let mut exceptions = main.exceptions;
    if level >= COMPLETE {
        if let Some(extra) = ANNOY.with(|e| e.borrow().as_ref().map(|e| e.url_cosmetic_resources(url))) {
            hide.extend(extra.hide_selectors);
            exceptions.extend(extra.exceptions);
        }
    }
    let mut script = String::new();
    if !hide.is_empty() {
        let css = format!("{}{{display:none!important}}", hide.join(","));
        script.push_str(&style_script(host_of(url), &css));
    }
    Some((script, !main.generichide, exceptions))
}

/// Sayfadaki sınıf ve kimliklere göre genel gizleme CSS'i.
pub fn generic_css(page_url: &str, classes: &[String], ids: &[String], exceptions: &HashSet<String>) -> Option<Vec<String>> {
    let level = level_for(page_url);
    if level < OPTIMAL {
        return None;
    }
    let mut selectors = ENGINE.with(|e| e.borrow().as_ref().map(|e| e.hidden_class_id_selectors(classes, ids, exceptions)))?;
    if level >= COMPLETE {
        if let Some(extra) = ANNOY.with(|e| e.borrow().as_ref().map(|e| e.hidden_class_id_selectors(classes, ids, exceptions))) {
            selectors.extend(extra);
        }
    }
    selectors.sort_unstable(); selectors.dedup();
    (!selectors.is_empty()).then(|| selectors.into_iter().map(|s| format!("{s}{{display:none!important}}")).collect())
}

/// Belge oluşur oluşmaz `<style>` ekleyen betik (yalnızca o sitenin üst çerçevesinde).
fn style_script(host: &str, css: &str) -> String {
    let host = serde_json::to_string(host).unwrap_or_default();
    let css = serde_json::to_string(css).unwrap_or_default();
    format!("(()=>{{if(window.top!==window||location.hostname.replace(/^www\\./,'')!=={host})return;const add=()=>{{if(document.querySelector('#challenge-form,#cf-challenge-running,script[src*=\"/cdn-cgi/challenge-platform/\"]'))return;let s=window.__sqPageStyle;if(!s?.isConnected){{s=document.createElement('style');(document.head||document.documentElement).appendChild(s);window.__sqPageStyle=s;}}if(s.textContent!=={css})s.textContent={css};}};if(document.documentElement)add();else document.addEventListener('readystatechange',add,{{once:true}});}})();")
}

/// Sonradan eklenen genel CSS için `ExecuteScript` betiği.
pub fn append_css_script(rules: &[String]) -> String {
    let rules = serde_json::to_string(rules).unwrap_or_default();
    format!("(()=>{{if(document.querySelector('#challenge-form,#cf-challenge-running,script[src*=\"/cdn-cgi/challenge-platform/\"]'))return;let state=window.__sqGenericStyle;if(!state?.node?.isConnected){{const node=document.createElement('style');(document.head||document.documentElement).appendChild(node);state=window.__sqGenericStyle={{node,rules:new Set()}};}}for(const rule of {rules}){{if(state.rules.has(rule))continue;try{{state.node.sheet.insertRule(rule,state.node.sheet.cssRules.length);state.rules.add(rule);}}catch{{}}}}}})();")
}

/// Sayfadaki sınıf/kimlik adlarını toplayıp Sqywein'e bildiren betik (her sayfaya).
pub const COLLECTOR_SCRIPT: &str = r#"(() => {
  if (window.top !== window || !window.chrome || !window.chrome.webview) return;
  let observer = null, enabled = false, walker = null, root = null, scanTimer = 0;
  const roots = new Set();
  const seenC = new Set(), seenI = new Set();
  let pendingC = [], pendingI = [], timer = 0;
  const flush = () => {
    timer = 0;
    if (!pendingC.length && !pendingI.length) return;
    window.chrome.webview.postMessage({ type: 'sq.cosmetic', classes: pendingC, ids: pendingI });
    pendingC = []; pendingI = [];
  };
  const remember = (name, seen, pending) => {
    if (!name || name.length > 200 || seen.has(name)) return;
    if (seen.size >= 16000) seen.delete(seen.values().next().value);
    seen.add(name); pending.push(name);
    if (pending.length >= 2000) { clearTimeout(timer); flush(); }
  };
  const inspect = n => {
    if (n.nodeType !== 1) return;
    remember(n.id, seenI, pendingI);
    for (const c of n.classList) remember(c, seenC, pendingC);
  };
  const step = () => {
    scanTimer = 0;
    const deadline = performance.now() + 4;
    let count = 0;
    while (enabled && count < 256 && performance.now() < deadline) {
      if (!walker) {
        root = roots.values().next().value;
        if (!root) break;
        roots.delete(root);
        if (!root.isConnected) continue;
        walker = document.createTreeWalker(root, NodeFilter.SHOW_ELEMENT);
        inspect(root); count++;
      }
      if (!root.isConnected) { walker = null; root = null; continue; }
      const n = walker.nextNode();
      if (n) { inspect(n); count++; } else { walker = null; root = null; }
    }
    if (!timer && (pendingC.length || pendingI.length)) timer = setTimeout(flush, 300);
    if (enabled && (walker || roots.size)) scanTimer = setTimeout(step, 40);
  };
  const scan = node => {
    if (!enabled || !node.isConnected) return;
    if (roots.size >= 128) { roots.clear(); roots.add(document); }
    else if (!roots.has(document)) roots.add(node);
    if (!scanTimer) scanTimer = setTimeout(step, 0);
  };
  const start = () => {
    if (!enabled || observer) return;
    scan(document);
    observer = new MutationObserver(ms => { for (const m of ms) for (const n of m.addedNodes) if (n.nodeType === 1) scan(n); });
    observer.observe(document.documentElement, { childList: true, subtree: true });
  };
  window.__sqCollect = on => {
    if (enabled === !!on) return;
    enabled = !!on;
    if (enabled) {
      if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', start, {once:true}); else start();
    } else {
      document.removeEventListener('DOMContentLoaded', start);
      observer?.disconnect(); observer = null;
      clearTimeout(timer); clearTimeout(scanTimer); timer = scanTimer = 0;
      roots.clear(); walker = root = null;
      seenC.clear(); seenI.clear(); pendingC = []; pendingI = [];
    }
  };
})();"#;

/// YouTube modülü: oynatıcı yanıtlarındaki reklam alanlarını budar, yine de
/// reklam gelirse sessize alıp atlar ve reklam kutularını gizler.
pub const YOUTUBE_SCRIPT: &str = r#"(() => {
  if (!/(^|\.)(youtube\.com|youtube-nocookie\.com)$/.test(location.hostname)) return;
  if (window.__sqYt?.setEnabled) { window.__sqYt.setEnabled(true); return; }
  let enabled = true, timer = 0, savedMute = null;
  const KEYS = ['adPlacements', 'playerAds', 'adSlots', 'adBreakHeartbeatParams', 'adBreakParams'];
  // Targeted equivalents of uBO json-prune/set/trusted-rpfr. Do not load
  // arbitrary downloaded JS: adblock-rust does not implement uBO's current
  // resource dependencies, conditional preprocessing or trusted edit grammar.
  // Sources: uAssets filters/filters.txt and filters/quick-fixes.txt (2026-12).
  const strip = (o, depth = 0) => {
    if (!enabled || !o || typeof o !== 'object') return o;
    if (depth > 8) return o;
    if (Array.isArray(o)) { for (const v of o) strip(v, depth + 1); return o; }
    for (const k of KEYS) if (k in o) delete o[k];
    // Follow only known response envelopes; never walk streamingData, signed
    // URLs, captions, DRM or arbitrary user/account objects.
    for (const k of ['playerResponse','response','endpoint','watchEndpoint','unserializedPrefetchData','reelWatchSequenceResponse']) {
      if (o[k]) strip(o[k], depth + 1);
    }
    if (Array.isArray(o.entries)) o.entries = o.entries.filter(v => !v?.command?.reelWatchEndpoint?.adClientParams?.isAd);
    return o;
  };
  const parse = JSON.parse;
  const stringify = JSON.stringify;
  const proxy = (target, call) => new Proxy(target, {apply:call});
  JSON.parse = proxy(parse, (target, self, args) => strip(Reflect.apply(target, self, args)));
  for (const key of ['ytInitialPlayerResponse','playerResponse','ytInitialData','ytInitialReelWatchSequenceResponse']) {
    let initial = window[key];
    try { Object.defineProperty(window, key, {configurable:true,get:()=>initial,set:v=>{initial=strip(v);}}); strip(initial); } catch {}
  }
  const isPlayer = url => {
    if (!url) return false;
    try {
      const u = new URL(url, location.href);
      return /(^|\.)(youtube\.com|youtube-nocookie\.com)$/.test(u.hostname)
        && (/^\/youtubei\/v1\/(player|next|reel\w*(?:\/reel_\w+)?|get_watch|navigation\/resolve_url)$/.test(u.pathname)
          || /^\/(playlist|watch|get_video_info)$/.test(u.pathname));
    } catch { return false; }
  };
  const stripText = text => {
    if (!enabled || typeof text !== 'string' || !/"(?:adPlacements|playerAds|adSlots|adBreakHeartbeatParams|adBreakParams|entries)"/.test(text)) return text;
    try { return stringify(strip(parse(text))); } catch { return text; } // XSSI/streaming/non-JSON: fail open.
  };
  // Preserve Response.url, headers, cloning and streaming instead of constructing
  // a different Response around a rewritten body.
  const responseJson = Response.prototype.json;
  Response.prototype.json = proxy(responseJson, (target, self, args) => {
    const pending = Reflect.apply(target, self, args);
    return isPlayer(self.url) ? pending.then(strip) : pending;
  });
  const responseText = Response.prototype.text;
  Response.prototype.text = proxy(responseText, (target, self, args) => {
    const pending = Reflect.apply(target, self, args);
    return isPlayer(self.url) ? pending.then(stripText) : pending;
  });
  for (const key of ['response','responseText']) {
    const descriptor = Object.getOwnPropertyDescriptor(XMLHttpRequest.prototype,key);
    if (!descriptor?.get || !descriptor.configurable) continue;
    // Preserve brand checks, responseType restrictions, constructor/prototype
    // identity and native-looking function name/length/toString via Proxy.
    const get = proxy(descriptor.get, (target, self, args) => {
      const value = Reflect.apply(target, self, args);
      if (!enabled || !isPlayer(self.responseURL)) return value;
      return typeof value === 'string' ? stripText(value) : strip(value);
    });
    try { Object.defineProperty(XMLHttpRequest.prototype,key,{...descriptor,get}); } catch {}
  }
  const css = '#masthead-ad,ytd-ad-slot-renderer,ytd-in-feed-ad-layout-renderer,ytd-banner-promo-renderer,'
    + 'ytd-promoted-sparkles-web-renderer,ytd-display-ad-renderer,ytd-companion-slot-renderer,#player-ads,'
    + 'ytd-statement-banner-renderer,.ytp-ad-overlay-container,ytd-rich-item-renderer:has(ytd-ad-slot-renderer),'
    + 'ytd-reel-video-renderer:has(.ytd-ad-slot-renderer){display:none!important}';
  let style, retry = '', retryVideo = '';
  const premium = () => window.ytInitialData?.topbar?.desktopTopbarRenderer?.logo?.topbarLogoRenderer?.iconImage?.iconType === 'YOUTUBE_PREMIUM_LOGO'
    || document.getElementById('masthead')?.getAttribute('logo-type') === 'YOUTUBE_PREMIUM_LOGO';
  // A bounded retry only for YouTube's explicit ad-blocker-not-allowed error.
  // Never mark UNPLAYABLE as OK, disable attestation/serverContractsSkip, or
  // reload login/age/region/captcha failures. They need the real server reply.
  JSON.stringify = proxy(stringify, (target, self, args) => {
    const value = args[0];
    if (enabled && retry && !premium() && value?.videoId === retryVideo && value?.playbackContext?.contentPlaybackContext
        && value?.context?.client?.clientName === 'WEB' && !value.attestationRequest) {
      const client = {...value.context.client,clientScreen:'CHANNEL'};
      args = [{...value,context:{...value.context,client}},...args.slice(1)];
    }
    return Reflect.apply(target, self, args);
  });
  const restoreMute = () => { if(savedMute){if(savedMute.video.muted)savedMute.video.muted=savedMute.muted;savedMute=null;} };
  const tick = () => {
    timer=0; if(!enabled)return;
    if(!style?.isConnected && document.documentElement){style=document.createElement('style');style.id='__sqYtStyle';style.textContent=css;(document.head||document.documentElement).append(style);}
    // Never conceal a modal with CSS: its backdrop, focus trap and scroll lock
    // would survive. Let YouTube close its own overlay; retain visible fallback.
    for(const dialog of document.querySelectorAll('tp-yt-paper-dialog:has(ytd-enforcement-message-view-model)')){
      if(dialog.opened || dialog.hasAttribute('opened') || getComputedStyle(dialog).display!=='none'){
        try{if(typeof dialog.close==='function')dialog.close();}catch{}
        if(getComputedStyle(dialog).display==='none' && (dialog.opened || dialog.hasAttribute('opened')))dialog.style.setProperty('display','block','important');
      }
    }
    const player=document.querySelector('.html5-video-player');
    try {
      const data=player?.getPlayerResponse?.(), progress=player?.getProgressState?.();
      const id=data?.videoDetails?.videoId, error=data?.playabilityStatus?.errorScreen;
      const reason=stringify(error || {});
      if(data?.playabilityStatus?.status==='OK')retryVideo='';
      if (id && !premium() && !data.videoDetails.isLive && !data.videoDetails.isLiveContent && !location.pathname.startsWith('/shorts/')) {
        if(data.playabilityStatus?.status==='UNPLAYABLE' && !error?.playerErrorMessageRenderer?.playerCaptchaViewModel
            && reason.includes('https://support.google.com/youtube/answer/3037019') && reason.includes('WEB_PAGE_TYPE_UNKNOWN')
            && retry!==id && typeof player.loadVideoById==='function') {
          retry=id;retryVideo=id;
          player.loadVideoById(id,Math.max(0,Number(progress?.current)||Number(data.playerConfig?.playbackStartConfig?.startSeconds)||0));
        }
        // SSAP segments share the content CDN. Only the player's explicit ad
        // diagnostic authorizes a seek; never infer ads from a CDN URL.
        if(player.getStatsForNerds?.()?.debug_info?.startsWith('SSAP, AD')
            && progress?.duration>0 && progress.duration<600 && progress.current<progress.duration
            && Number.isFinite(progress.duration)) player.seekTo?.(progress.duration);
      }
    } catch {}
    if(player?.classList.contains('ad-showing')&&!premium()){
      const video=player.querySelector('video');
      if(video){
        if(savedMute?.video!==video){restoreMute();savedMute={video,muted:video.muted};}
        video.muted=true;
        try{const details=player.getPlayerResponse?.()?.videoDetails;if(!premium()&&!details?.isLive&&!details?.isLiveContent&&Number.isFinite(video.duration)&&video.duration>0&&video.duration<600)video.currentTime=video.duration;}catch{}
      }
      for(const button of player.querySelectorAll('.ytp-skip-ad-button,.ytp-ad-skip-button,.ytp-ad-skip-button-modern,.ytp-skip-ad-button-v2'))button.click();
    }else restoreMute();
    // Idle hidden tabs do no polling. Finish an in-flight mute/skip cycle so
    // background playback cannot remain muted when the real content resumes.
    if(!document.hidden||savedMute)timer=setTimeout(tick,document.hidden?1500:500);
  };
  const observer=new MutationObserver(()=>{if(enabled&&!document.hidden&&!timer)timer=setTimeout(tick,100);});
  const setEnabled = on => {
    enabled=!!on;clearTimeout(timer);timer=0;observer.disconnect();
    if(!enabled){style?.remove();restoreMute();return;}
    observer.observe(document,{childList:true,subtree:true});tick();
  };
  window.__sqYt={setEnabled};
  document.addEventListener('playing',()=>{if(enabled&&!timer)timer=setTimeout(tick,100);},true);
  document.addEventListener('visibilitychange',()=>{clearTimeout(timer);timer=0;if(enabled&&!document.hidden)tick();});
  document.addEventListener('yt-navigate-finish',()=>{if(enabled){clearTimeout(timer);timer=setTimeout(tick,0);}});
  setEnabled(true);
})();"#;

// ---------- Yükleme ve güncelleme ----------

/// Kayıtlı motor dosyasının yaşı (yoksa `None`).
fn engine_age() -> Option<Duration> {
    let modified = std::fs::metadata(engine_file()).ok()?.modified().ok()?;
    SystemTime::now().duration_since(modified).ok()
}

pub fn last_updated() -> Option<SystemTime> {
    std::fs::metadata(engine_file()).ok()?.modified().ok()
}

fn read_engine(path: &std::path::Path) -> Option<Engine> {
    let bytes = std::fs::read(path).ok()?;
    let mut engine = Engine::default();
    engine.deserialize(&bytes).ok()?;
    Some(engine)
}

/// Diskteki derlenmiş motorları okur (arka planda çağrılır): (ana, rahatsız edici öğeler).
pub fn load_cached() -> Option<(Engine, Option<Engine>)> {
    Some((read_engine(&engine_file())?, read_engine(&annoy_file())))
}

pub fn needs_update() -> bool {
    engine_age().is_none_or(|age| age > UPDATE_EVERY) || !annoy_file().exists()
}

/// Listeleri indirip tek motorda derler ve diske yazar. İnemeyen liste için önceki kopya kullanılır.
fn build_set(lists: &[(&str, &str, bool)], out: &std::path::Path) -> Option<Engine> {
    let lists_dir = dir().join("lists");
    let _ = std::fs::create_dir_all(&lists_dir);
    let mut set = FilterSet::new(false);
    let mut any = false;
    for (name, url, trusted) in lists {
        let path = lists_dir.join(format!("{name}.txt"));
        let text = match net::fetch(url, 16 * 1024 * 1024).filter(|b| b.len() > 1000) {
            Some(bytes) => {
                let _ = std::fs::write(&path, &bytes);
                String::from_utf8_lossy(&bytes).into_owned()
            }
            None => match std::fs::read_to_string(&path) {
                Ok(t) => t,
                Err(_) => continue,
            },
        };
        let opts = ParseOptions {
            // uBlock'un kendi listeleri uBlock'ta da "güvenilir" sayılır.
            permissions: if *trusted { PermissionMask::from_bits(0xFF) } else { PermissionMask::default() },
            ..Default::default()
        };
        set.add_filter_list(text, opts);
        any = true;
    }
    if !any {
        return None;
    }
    let engine = Engine::new_with_filter_set(set);
    let temp = out.with_extension("tmp");
    if std::fs::write(&temp, engine.serialize()).is_ok() {
        let _ = std::fs::rename(&temp, out);
    }
    Some(engine)
}

/// Tüm listeleri yeniler (arka planda çağrılır).
pub fn build() -> Option<(Engine, Option<Engine>)> {
    let main = build_set(LISTS, &engine_file())?;
    Some((main, build_set(ANNOYANCE_LISTS, &annoy_file())))
}

/// WebView2 kaynak bağlamı → adblock istek türü.
pub fn request_kind(context: i32, is_document_of_page: bool) -> &'static str {
    use webview2_com::Microsoft::Web::WebView2::Win32::*;
    match webview2_com::Microsoft::Web::WebView2::Win32::COREWEBVIEW2_WEB_RESOURCE_CONTEXT(context) {
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT if is_document_of_page => "document",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT => "subdocument",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_STYLESHEET => "stylesheet",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_IMAGE => "image",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_MEDIA => "media",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FONT => "font",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_SCRIPT => "script",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_XML_HTTP_REQUEST => "xmlhttprequest",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FETCH => "xmlhttprequest",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_WEBSOCKET => "websocket",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_PING => "ping",
        _ => "other",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_engine() -> Engine {
        let mut set = FilterSet::new(false);
        set.add_filter_list(
            "||doubleclick.net^\n||googlesyndication.com^\n/pagead/*\nexample.com##.ad-banner\n##.sponsored-box\n".into(),
            ParseOptions::default(),
        );
        Engine::new_with_filter_set(set)
    }

    #[test]
    fn verification_resources_survive_filters_without_allowing_analytics(){
        let mut filters=FilterSet::new(false);filters.add_filter_list("/cdn-cgi/\n||challenges.cloudflare.com^\n".into(),ParseOptions::default());
        install(Engine::new_with_filter_set(filters),None);set_enabled(true);set_levels(COMPLETE,[]);set_page(987,"https://example.test/");
        assert!(!should_block(987,"https://example.test/cdn-cgi/challenge-platform/h/b/jsd/main.js","script"));
        assert!(!should_block(987,"https://challenges.cloudflare.com/turnstile/v0/api.js","script"));
        assert!(should_block(987,"https://example.test/cdn-cgi/rum","xmlhttprequest"));
        forget(987);release();
    }
    #[test]
    fn ag_engeli() {
        install(test_engine(), None);
        set_enabled(true);
        set_levels(OPTIMAL, []);
        set_page(1, "https://example.com/haber");
        assert!(should_block(1, "https://securepubads.g.doubleclick.net/tag/js/gpt.js", "script"));
        assert!(should_block(1, "https://www.youtube.com/pagead/viewthroughconversion/1", "image"));
        assert!(!should_block(1, "https://example.com/style.css", "stylesheet"));
        assert_eq!(blocked_count(1), 2);
        // "Kapalı" seçilen sitede engel yok; "Temel"de istekler engellenir ama kutular gizlenmez.
        set_levels(OPTIMAL, [("example.com".to_string(), OFF)]);
        assert!(!should_block(1, "https://securepubads.g.doubleclick.net/tag/js/gpt.js", "script"));
        set_levels(OPTIMAL, [("example.com".to_string(), BASIC)]);
        assert!(should_block(1, "https://securepubads.g.doubleclick.net/tag/js/gpt.js", "script"));
        assert!(page_resources("https://example.com/").is_none());
    }

    #[test]
    fn kozmetik() {
        install(test_engine(), None);
        set_enabled(true);
        set_levels(OPTIMAL, []);
        let (script, generic, exceptions) = page_resources("https://example.com/").unwrap();
        assert!(script.contains(".ad-banner"));
        assert!(generic);
        let css = generic_css("https://example.com/", &["sponsored-box".into()], &[], &exceptions).unwrap();
        assert!(css.iter().any(|s| s.contains(".sponsored-box")));
    }

    #[test]
    fn media_cdn_generic_rules_do_not_break_manifests_or_segments() {
        let mut set = FilterSet::new(false);
        set.add_filter_list("/tracking/\n/banner\n||ads.example^\n/ads/\n||scoped-ads.example^$domain=example.com\n".into(), ParseOptions::default());
        install(Engine::new_with_filter_set(set), None);
        set_enabled(true);
        set_levels(COMPLETE, []);
        set_page(42, "https://example.com/watch");
        for (url, kind) in [
            ("https://cdn.example/tracking/master.m3u8?token=secret", "xmlhttprequest"),
            ("https://cdn.example/banner/manifest.mpd", "xmlhttprequest"),
            ("https://cdn.example/tracking/chunk.m4s", "xmlhttprequest"),
            ("https://cdn.example/tracking/segment.TS?x=1", "xmlhttprequest"),
            ("https://cdn.example/tracking/opaque-signed-resource", "media"),
        ] { assert!(!should_block(42, url, kind), "{url}"); }
        for (url, kind) in [
            ("https://ads.example/ad.m3u8", "xmlhttprequest"),
            ("https://scoped-ads.example/master.m3u8", "media"),
            ("https://cdn.example/ads/master.m3u8", "xmlhttprequest"),
            ("https://cdn.example/ADS/master.m3u8", "xmlhttprequest"),
            ("https://cdn.example/tracking/code.js?file=master.m3u8", "script"),
            ("https://cdn.example/tracking/pixel", "image"),
        ] { assert!(should_block(42, url, kind), "{url}"); }
        assert_eq!(request_kind(webview2_com::Microsoft::Web::WebView2::Win32::COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FETCH.0, false), "xmlhttprequest");
    }

    /// Betikleri dosyaya yazar; `node --check` ile doğrulanır.
    #[test]
    #[ignore]
    fn betikleri_yaz() {
        let dir = std::env::temp_dir().join("sqywein-js");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("youtube.js"), youtube_script(true, &["example.com".into()], &["m.example.org".into()])).unwrap();
        std::fs::write(dir.join("collector.js"), COLLECTOR_SCRIPT).unwrap();
        std::fs::write(dir.join("style.js"), style_script("ornek.com", "a[href*='x']{display:none!important}")).unwrap();
        std::fs::write(dir.join("append.js"), append_css_script(&[".ad{display:none}".into(), ".another{display:none}".into()])).unwrap();
    }

    /// Ağ gerektirir: `cargo test -- --ignored gercek_listeler --nocapture`
    #[test]
    #[ignore]
    fn gercek_listeler() {
        net::init_thread();
        std::env::set_var("SQYWEIN_DATA", std::env::temp_dir().join("sqywein-adblock-test"));
        let started = std::time::Instant::now();
        let (engine, annoy) = build().expect("listeler inemedi");
        println!("derleme: {:?}, boyut: {} KB, çerez listesi: {}", started.elapsed(), engine.serialize().len() / 1024, annoy.is_some());
        install(engine, annoy);
        set_enabled(true);
        set_levels(OPTIMAL, []);
        set_page(7, "https://www.haberturk.com/");
        for (u, k) in [
            ("https://securepubads.g.doubleclick.net/tag/js/gpt.js", "script"),
            ("https://pagead2.googlesyndication.com/pagead/js/adsbygoogle.js", "script"),
            ("https://www.google-analytics.com/analytics.js", "script"),
            ("https://www.youtube.com/api/stats/ads?ver=2", "xhr"),
        ] {
            println!("{u} → {}", should_block(7, u, k));
        }
        let (script, generic, _) = page_resources("https://www.haberturk.com/").unwrap();
        println!("habertürk kozmetik: {} karakter, data-adv: {}, genel: {generic}", script.len(), script.contains("data-adv"));
        let started = std::time::Instant::now();
        let loaded = load_cached().expect("önbellek okunamadı");
        println!("diskten yükleme: {:?}", started.elapsed());
        drop(loaded);
    }
}
