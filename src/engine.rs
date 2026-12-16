//! WebView2 motoru: ortam, sekme görünümleri ve olaylar.
//!
//! Motorun geri çağrıları uygulama durumuna doğrudan dokunmaz; olayı kuyruğa
//! koyup ana pencereye mesaj gönderir. Böylece iç içe çağrılar (re-entrancy)
//! ve aynı anda iki yerden durum değiştirme sorunu hiç oluşmaz.

use crate::{image::Image, state::Settings, ui, url};
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    sync::{atomic::{AtomicIsize, Ordering}, Mutex},
};
use webview2_com::{Microsoft::Web::WebView2::Win32::*, *};
use windows::{
    core::*,
    Win32::{Foundation::*, System::Com::IStream, UI::{Shell::SHCreateMemStream, WindowsAndMessaging::*}},
};
// webview2_com'un kendi Result türü de var; Windows'unkini kullanıyoruz.
use windows::core::Result;

pub const WM_ENGINE: u32 = WM_APP + 1;

/// A deferred popup request must always be completed, even if its tab closes.
pub struct WindowRequest {
    args: ICoreWebView2NewWindowRequestedEventArgs,
    deferral: Option<ICoreWebView2Deferral>,
}
impl WindowRequest {
    pub fn attach(mut self, view: &ICoreWebView2) -> Result<()> {
        unsafe { self.args.SetNewWindow(view)?; self.args.SetHandled(true)?; }
        if let Some(d) = self.deferral.take() { unsafe { d.Complete()?; } }
        Ok(())
    }
}
impl Drop for WindowRequest {
    fn drop(&mut self) { if let Some(d) = self.deferral.take() { unsafe { let _ = d.Complete(); } } }
}

pub struct PermissionRequest {
    pub origin: String,
    pub kind: i32,
    args: ICoreWebView2PermissionRequestedEventArgs,
    deferral: Option<ICoreWebView2Deferral>,
}
impl PermissionRequest {
    pub fn decide(mut self, allow: bool, persist: bool) {
        unsafe {
            if let Ok(a3) = self.args.cast::<ICoreWebView2PermissionRequestedEventArgs3>() { let _ = a3.SetSavesInProfile(persist); }
            let _ = self.args.SetState(if allow { COREWEBVIEW2_PERMISSION_STATE_ALLOW } else { COREWEBVIEW2_PERMISSION_STATE_DENY });
            if let Some(d) = self.deferral.take() { let _ = d.Complete(); }
        }
    }
}
impl Drop for PermissionRequest {
    fn drop(&mut self) { unsafe {
        if let Some(d) = self.deferral.take() {
            if let Ok(a3) = self.args.cast::<ICoreWebView2PermissionRequestedEventArgs3>() { let _ = a3.SetSavesInProfile(false); }
            let _ = self.args.SetState(COREWEBVIEW2_PERMISSION_STATE_DEFAULT); let _ = d.Complete();
        }
    } }
}

/// Keeps the runtime's exact context-menu commands alive until selection/dismissal.
pub struct ContextEntry {
    pub label:String,
    pub command:i32,
    pub enabled:bool,
    pub checked:bool,
    pub separator:bool,
    pub children:Vec<ContextEntry>,
}
pub struct ContextRequest {
    pub location:POINT,
    pub entries:Vec<ContextEntry>,
    args:ICoreWebView2ContextMenuRequestedEventArgs,
    deferral:Option<ICoreWebView2Deferral>,
}
impl ContextRequest {
    fn new(args:&ICoreWebView2ContextMenuRequestedEventArgs)->Result<Self>{
        let entries=context_entries(&unsafe{args.MenuItems()?},0)?;
        let mut location=POINT::default();unsafe{args.Location(&mut location)?;}
        let deferral=unsafe{args.GetDeferral()?};
        let mut request=Self{location,entries,args:args.clone(),deferral:Some(deferral)};
        if let Err(error)=unsafe{args.SetHandled(true)}{if let Some(d)=request.deferral.take(){unsafe{let _=d.Complete();}}return Err(error);}
        Ok(request)
    }
    pub fn select(mut self,command:i32){unsafe{let _=self.args.SetSelectedCommandId(command);if let Some(d)=self.deferral.take(){let _=d.Complete();}}}
}
impl Drop for ContextRequest{fn drop(&mut self){unsafe{if let Some(d)=self.deferral.take(){let _=self.args.SetSelectedCommandId(-1);let _=d.Complete();}}}}
fn context_entries(collection:&ICoreWebView2ContextMenuItemCollection,depth:usize)->Result<Vec<ContextEntry>>{
    if depth>8{return Ok(vec![]);}let mut count=0;unsafe{collection.Count(&mut count)?;}
    let mut entries=Vec::new();for n in 0..count.min(100){unsafe{
        let item=collection.GetValueAtIndex(n)?;let mut kind=COREWEBVIEW2_CONTEXT_MENU_ITEM_KIND_COMMAND;item.Kind(&mut kind)?;
        let label=string(|p|item.Label(p)).replace("&&","\0").replace('&',"").replace('\0',"&");
        let mut command=0;item.CommandId(&mut command)?;
        let enabled=flag(|p|item.IsEnabled(p));let checked=flag(|p|item.IsChecked(p));
        let children=if kind==COREWEBVIEW2_CONTEXT_MENU_ITEM_KIND_SUBMENU{context_entries(&item.Children()?,depth+1)?}else{vec![]};
        entries.push(ContextEntry{label,command,enabled,checked,separator:kind==COREWEBVIEW2_CONTEXT_MENU_ITEM_KIND_SEPARATOR,children});
    }}Ok(entries)
}

/// Registration completion is a barrier before attaching the new window.
pub fn prepare_window(view: &ICoreWebView2, id: u32) {
    let handler = AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(move |result, _| {
        push(Event::WindowReady(id, result.is_ok())); Ok(())
    }));
    unsafe { if view.AddScriptToExecuteOnDocumentCreated(w!("void 0;"), &handler).is_err() { push(Event::WindowReady(id, false)); } }
}

pub enum Event {
    EnvReady(Option<ICoreWebView2Environment>),
    Permission(u32, Box<PermissionRequest>),
    ContextMenu(u32,Box<ContextRequest>),
    ViewReady(u32, Option<ICoreWebView2Controller>),
    /// Ana çerçevede yeni gezinme başladı (hedef adres).
    NavStarting(u32, String),
    Suspended(u32, u64, bool),
    SleepChecked(u32, u64, bool, bool),
    /// Sayfadaki sınıf ve kimlik adları (genel kozmetik kurallar için).
    Cosmetic(u32, Vec<String>, Vec<String>),
    /// Belge oluşurken çalışan betiğin kimliği: (sekme, yuva, kimlik).
    ScriptAdded(u32, u8, u64, String),
    NavCompleted(u32, bool, COREWEBVIEW2_WEB_ERROR_STATUS),
    ExternalLaunch(u32),
    SourceChanged(u32),
    TitleChanged(u32),
    HistoryChanged(u32),
    NewWindow(u32, String, Box<WindowRequest>),
    WindowReady(u32, bool),
    CloseRequested(u32),
    ProcessFailed(u32, COREWEBVIEW2_PROCESS_FAILED_KIND),
    Shortcut(u32, u32),
    LinkPreview(u32, String),
    Thumbnail(u64, u32, String),
    OcrRequested(u32),
    OcrCaptured(u32, u64, u64, Option<Image>),
    FullScreen(u32),
    FaviconChanged(u32),
    /// Site simgesi: çözülmüş resim ve önbelleğe yazılacak PNG baytları.
    Favicon(u32, Option<Image>, Vec<u8>),
    /// Oturum çerezlerinin anlık görüntüsü (kapanırken saklanır).
    Cookies(String, u64, Option<Vec<CookieData>>),
    DataCleared(String, Option<u32>, bool),
    Zoom(u32),
    /// İç sayfadan gelen mesaj (JSON).
    WebMessage(u32, String, String),
    Scroll(u32, String, [f64; 2]),
    Security(u32, serde_json::Value),
    SitePermissions(u32,u64,String,serde_json::Value),
    SiteCleared(String,u32,u64,String,bool),
    PageReply(u32, String),
    /// Mağazadaki "Chrome'a ekle" düğmesine basıldı: uzantının mağaza kimliği.
    StoreInstall(String),
    /// Sayfadaki giriş formundan gelen mesaj: (sekme, çerçeve (iframe ise), belgenin adresi, JSON).
    Password(u32, Option<ICoreWebView2Frame>, String, String),
    /// İndirme başladı: (indirmeyi başlatan sekme, işlem).
    DownloadStarted(u32, ICoreWebView2DownloadOperation),
    DownloadChanged(u32),
    /// Gizli hesap görünümünde çalıştırılan betiğin sonucu.
    Script(u32, String),
    Extensions(Vec<ExtensionInfo>),
    ExtensionAdded(Option<ICoreWebView2BrowserExtension>),
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
pub struct CookieData {
    pub name: String,
    pub value: String,
    pub domain: String,
    pub path: String,
    pub http_only: bool,
    pub secure: bool,
    pub same_site: i32,
}
impl Drop for CookieData {fn drop(&mut self){use zeroize::Zeroize;self.value.zeroize();}}

pub struct ExtensionInfo {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub ext: ICoreWebView2BrowserExtension,
}

/// Arka plan iş parçacıklarından gelen sonuçlar (indirilen avatar, uzantı paketi).
pub enum Background {
    Avatar(String, Option<Image>),
    ExtensionUnpacked(std::result::Result<std::path::PathBuf, String>),
    /// Hiç ziyaret edilmemiş sitenin simgesi (alan adı, PNG baytları).
    Favicon(String, Vec<u8>),
    /// Arama önerileri (istek sırası, öneriler).
    Suggestions(u64, Vec<String>),
    /// Reklam engelleyici motoru (diskten ya da yeni derlenmiş).
    Adblock(Option<Box<(crate::adblock::Engine, Option<crate::adblock::Engine>)>>, bool, bool),
    /// Güncelleme denetiminin sonucu.
    Update(crate::update::Outcome),
    /// Windows Hello sonucu (istek kimliği, sonuç).
    Hello(u32, crate::hello::Outcome),
    /// Sayfa çevirisinden bir grup (sekme, belge sırası, (düğüm, metin)).
    Translated(u32, u64, Vec<(u32, String)>, bool),
    Ocr(u32, u64, u64, std::result::Result<String, String>),
    Preview(u64, serde_json::Value),
    /// Başlangıç sayfası kartları: hava durumu (bulunan konumla) ve döviz kurları.
    Weather(crate::widgets::WeatherState, Option<crate::widgets::Location>),
    Rates(Option<crate::widgets::Rates>),
}

static BACKGROUND: Mutex<Vec<Background>> = Mutex::new(Vec::new());
static TARGET_RAW: AtomicIsize = AtomicIsize::new(0);

/// Başka bir iş parçacığından sonuç bırakır ve ana pencereyi uyandırır.
pub fn push_background(b: Background) {
    if let Ok(mut q) = BACKGROUND.lock() {
        q.push(b);
    }
    let hwnd = HWND(TARGET_RAW.load(Ordering::Relaxed) as _);
    unsafe { let _ = PostMessageW(Some(hwnd), WM_ENGINE, WPARAM(0), LPARAM(0)); }
}

pub fn take_background() -> Vec<Background> {
    BACKGROUND.lock().map(|mut q| std::mem::take(&mut *q)).unwrap_or_default()
}

thread_local! {
    static QUEUE: RefCell<VecDeque<Event>> = const { RefCell::new(VecDeque::new()) };
    static TARGET: Cell<HWND> = Cell::new(HWND::default());
}

pub fn set_target(hwnd: HWND) {
    TARGET.with(|t| t.set(hwnd));
    TARGET_RAW.store(hwnd.0 as isize, Ordering::Relaxed);
}

pub fn push(e: Event) {
    let first = QUEUE.with(|q| {
        let mut q = q.borrow_mut();
        q.push_back(e);
        q.len() == 1
    });
    if first {
        let hwnd = TARGET.with(|t| t.get());
        unsafe { let _ = PostMessageW(Some(hwnd), WM_ENGINE, WPARAM(0), LPARAM(0)); }
    }
}

pub fn pop() -> Option<Event> {
    QUEUE.with(|q| q.borrow_mut().pop_front())
}

pub fn create_environment(user_data: &str, gpu: bool, _shield: bool) -> Result<()> {
    let options = CoreWebView2EnvironmentOptions::default();
    unsafe {
        // Aynı siteyi paylaşan sekmeler aynı süreci kullansın.
        let mut args = String::from("--process-per-site");
        if !gpu {
            args.push_str(" --disable-gpu --disable-gpu-compositing");
        }
        // Tracking prevention is controlled by the profile below. Chromium's
        // experimental blanket 3PC phaseout also strips authenticated CDN
        // manifest credentials (JW 232011), without any per-site recovery API.
        options.set_additional_browser_arguments(args);
        options.set_are_browser_extensions_enabled(true);
        // İnce, sayfanın üstünde süzülen modern kaydırma çubukları.
        options.set_scroll_bar_style(COREWEBVIEW2_SCROLLBAR_STYLE_FLUENT_OVERLAY);
    }
    let options: ICoreWebView2EnvironmentOptions = options.into();
    let handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(|result, env| {
        push(Event::EnvReady(if result.is_ok() { env } else { None }));
        Ok(())
    }));
    unsafe {
        CreateCoreWebView2EnvironmentWithOptions(PCWSTR::null(), &HSTRING::from(user_data), &options, &handler)
    }
}

/// `profile`: WebView2 profil klasörü adı; `private`: gizli sekme (iz bırakmaz).
pub fn create_view(env: &ICoreWebView2Environment, parent: HWND, id: u32, profile: &str, private: bool) -> Result<()> {
    let handler = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(move |result, ctrl| {
        push(Event::ViewReady(id, if result.is_ok() { ctrl } else { None }));
        Ok(())
    }));
    unsafe {
        let env10: ICoreWebView2Environment10 = env.cast()?;
        let options = env10.CreateCoreWebView2ControllerOptions()?;
        options.SetProfileName(&HSTRING::from(profile))?;
        options.SetIsInPrivateModeEnabled(private)?;
        env10.CreateCoreWebView2ControllerWithOptions(parent, &options, &handler)
    }
}

/// Yeni görünümün ayarları ve olay bağlantıları.
/// Kapalı kalkanda dış istekleri süreçler arası Rust köprüsüne taşımayız.
pub fn set_network_interception(view: &ICoreWebView2, enabled: bool) -> Result<()> {
    unsafe {
        let pattern = HSTRING::from("*");
        if let Ok(v22) = view.cast::<ICoreWebView2_22>() {
            let _ = v22.RemoveWebResourceRequestedFilterWithRequestSourceKinds(
                &pattern, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
                COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_ALL);
            if enabled { v22.AddWebResourceRequestedFilterWithRequestSourceKinds(&pattern,
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL, COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_ALL)?; }
        } else {
            let _ = view.RemoveWebResourceRequestedFilter(&pattern, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL);
            if enabled { view.AddWebResourceRequestedFilter(&pattern, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL)?; }
        }
        Ok(())
    }
}

pub fn configure(ctrl: &ICoreWebView2Controller, id: u32, background: u32, prefs: &Settings) -> Result<ICoreWebView2> {
    configure_mode(ctrl, id, background, prefs, false, None)
}
pub fn configure_preview(ctrl: &ICoreWebView2Controller, id: u32, background: u32, prefs: &Settings, target: &str) -> Result<ICoreWebView2> {
    configure_mode(ctrl, id, background, prefs, true, target.starts_with("file://").then(|| target.to_string()))
}
fn configure_mode(ctrl: &ICoreWebView2Controller, id: u32, background: u32, prefs: &Settings, preview: bool, preview_file: Option<String>) -> Result<ICoreWebView2> {
    unsafe {
        let view = ctrl.CoreWebView2()?;

        // Sayfa yüklenene kadar beyaz parlama olmasın.
        if let Ok(c2) = ctrl.cast::<ICoreWebView2Controller2>() {
            let _ = c2.SetDefaultBackgroundColor(COREWEBVIEW2_COLOR {
                A: 255,
                R: (background >> 16) as u8,
                G: (background >> 8) as u8,
                B: background as u8,
            });
        }

        let settings = view.Settings()?;
        settings.SetAreHostObjectsAllowed(false)?;
        if !preview {
            if let Ok(receiver)=view.GetDevToolsProtocolEventReceiver(w!("Security.visibleSecurityStateChanged")) {
                let _=receiver.add_DevToolsProtocolEventReceived(&DevToolsProtocolEventReceivedEventHandler::create(Box::new(move |_,args| {
                    if let Some(args)=args {
                        if let Ok(value)=serde_json::from_str::<serde_json::Value>(&string(|p|args.ParameterObjectAsJson(p))) { push(Event::Security(id,value["visibleSecurityState"].clone())); }
                    } Ok(())
                })), &mut 0);
                let _=view.CallDevToolsProtocolMethod(w!("Security.enable"),w!("{}"),&CallDevToolsProtocolMethodCompletedHandler::create(Box::new(|_,_|Ok(()))));
            }
        }
        settings.SetIsStatusBarEnabled(true)?;
        // Hatalarda motorun (Edge'in) sayfası değil, Sqywein'in kendi sayfası görünür.
        settings.SetIsBuiltInErrorPageEnabled(preview)?;
        if preview { settings.SetIsWebMessageEnabled(false)?; settings.SetAreDefaultScriptDialogsEnabled(false)?; settings.SetAreDefaultContextMenusEnabled(false)?; }
        if !preview {
            let mut permission_token = 0;
            view.add_PermissionRequested(&PermissionRequestedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                if let Ok(a2) = args.cast::<ICoreWebView2PermissionRequestedEventArgs2>() { a2.SetHandled(true)?; }
                let origin = crate::passwords::origin(&string(|p| args.Uri(p))).unwrap_or_default();
                let mut kind = COREWEBVIEW2_PERMISSION_KIND_UNKNOWN_PERMISSION;
                args.PermissionKind(&mut kind)?;
                crate::log::line(&format!("PERMISSION #{id} kind={} origin={origin}", kind.0));
                let deferral = args.GetDeferral()?;
                push(Event::Permission(id, Box::new(PermissionRequest {origin,kind:kind.0,args,deferral:Some(deferral)}))); Ok(())
            })), &mut permission_token)?;
        }
        if let Ok(s4) = settings.cast::<ICoreWebView2Settings4>() {
            // Şifreleri motorun kendi deposu değil, Sqywein'in şifre yöneticisi saklar.
            let _ = s4.SetIsPasswordAutosaveEnabled(false);
            let _ = s4.SetIsGeneralAutofillEnabled(prefs.autofill && !preview);
        }
        apply_tracking(&view, &prefs.tracking);
        apply_color_scheme(&view);
        // Sayfadaki sınıf/kimlik adlarını toplayıp genel gizleme kuralları için bildirir.
        let _ = view.AddScriptToExecuteOnDocumentCreated(
            &HSTRING::from(crate::compat::guard_script(crate::adblock::COLLECTOR_SCRIPT)),
            &AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(|_, _| Ok(()))),
        );
        if !preview {
        // Giriş formlarını tanıyıp şifre yöneticisiyle doldurur.
        let _ = view.AddScriptToExecuteOnDocumentCreated(
            &HSTRING::from(crate::compat::guard_script(&include_str!("../ui/autofill.js").replace("/*__SQ_THEME__*/null", &crate::theme::message().to_string()))),
            &AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(|_, _| Ok(()))),
        );
        }
        let _ = view.AddScriptToExecuteOnDocumentCreated(w!("document.addEventListener('click',e=>{if(!e.isTrusted||!e.shiftKey||e.ctrlKey||e.altKey||e.metaKey||e.button!==0)return;const a=e.target.closest&&e.target.closest('a[href]');if(!a||!/^https?:$/.test(a.protocol))return;e.preventDefault();e.stopImmediatePropagation();window.open(a.href,'_sqywein_preview');},true);"), &AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(|_, _| Ok(()))));
        if preview {
            view.add_PermissionRequested(&PermissionRequestedEventHandler::create(Box::new(|_, args| { if let Some(args) = args { if let Ok(a3) = args.cast::<ICoreWebView2PermissionRequestedEventArgs3>() { a3.SetSavesInProfile(false)?; } args.SetState(COREWEBVIEW2_PERMISSION_STATE_DENY)?; } Ok(()) })), &mut 0)?;
        }
        // Mağazadaki "Chrome'a ekle" düğmesi bizim kurulumumuza bağlanır.
        let _ = view.AddScriptToExecuteOnDocumentCreated(
            &HSTRING::from(crate::compat::guard_script(STORE_SCRIPT)),
            &AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(|_, _| Ok(()))),
        );
        let _ = view.AddScriptToExecuteOnDocumentCreated(
            &HSTRING::from(crate::compat::guard_script(REST_GUARD)),
            &AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(|_, _| Ok(()))),
        );
        set_download_folder(&view);
        if !prefs.download_folder.is_empty() {
            if let Some(p) = profile(&view) { let _ = p.SetDefaultDownloadFolderPath(&HSTRING::from(&prefs.download_folder)); }
        }
        if prefs.privacy_shield {
            // Global Privacy Control ve Do Not Track: sitelere "verimi satma/paylaşma" sinyali.
            let script = "try{Object.defineProperty(Navigator.prototype,'globalPrivacyControl',{get:()=>true,configurable:true});\
                Object.defineProperty(Navigator.prototype,'doNotTrack',{get:()=>'1',configurable:true});}catch(e){}";
            let _ = view.AddScriptToExecuteOnDocumentCreated(
                &HSTRING::from(script),
                &AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(|_, _| Ok(()))),
            );
        }

        // İç sayfalar (sqywein://…) bellekten sunulur.
        // Bu filtre gezinme sırasında hiç kaldırılmaz: sıradaki iç isteği kaçırmayız.
        if let Ok(v22) = view.cast::<ICoreWebView2_22>() {
            v22.AddWebResourceRequestedFilterWithRequestSourceKinds(&HSTRING::from("https://sqywein.ui/*"),
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL, COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_ALL)?;
        } else {
            view.AddWebResourceRequestedFilter(&HSTRING::from("https://sqywein.ui/*"), COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL)?;
        }
        set_network_interception(&view, prefs.adblock)?;
        let env = view.cast::<ICoreWebView2_2>()?.Environment()?;
        let mut token = Default::default();
        view.add_WebResourceRequested(
            &WebResourceRequestedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                let request = args.Request()?;
                let mut uri = PWSTR::null();
                request.Uri(&mut uri)?;
                let uri = take_pwstr(uri);
                let themed;
                let (status, reason, body, mime) = if url::is_internal(&uri) {
                    match ui::file(&uri) {
                        // Ortak stil dosyası seçili vurgu rengiyle sunulur.
                        Some((body, mime)) if mime == "text/css" => {
                            themed = format!("{}\n{}", String::from_utf8_lossy(body), crate::theme::css());
                            (200, "OK", themed.as_bytes(), mime)
                        }
                        Some((body, mime)) => (200, "OK", body, mime),
                        None => (404, "Not Found", &b"Bulunamadi"[..], "text/plain"),
                    }
                } else {
                    let mut context = COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL;
                    args.ResourceContext(&mut context)?;
                    let kind = crate::adblock::request_kind(context.0, uri == crate::adblock::page(id));
                    if !crate::adblock::should_block(id, &uri, kind) {
                        return Ok(()); // Dokunulmaz: istek normal yoluna devam eder.
                    }
                    (403, "Blocked", &b""[..], "text/plain")
                };
                let stream: Option<IStream> = SHCreateMemStream(Some(body));
                let headers = format!("Content-Type: {mime}; charset=utf-8\r\nCache-Control: no-store");
                let response = env.CreateWebResourceResponse(stream.as_ref(), status, &HSTRING::from(reason), &HSTRING::from(headers))?;
                args.SetResponse(&response)?;
                Ok(())
            })),
            &mut token,
        )?;
        // Yalnızca iç sayfaların mesajları dinlenir.
        view.add_WebMessageReceived(
            &WebMessageReceivedEventHandler::create(Box::new(move |sender, args| {
                let Some(args) = args else { return Ok(()) };
                if preview { return Ok(()); }
                let mut source = PWSTR::null();
                args.Source(&mut source)?;
                let source = take_pwstr(source);
                let Some(sender) = sender else { return Ok(()) };
                if string(|p| sender.Source(p)) != source { return Ok(()); }
                let mut json = PWSTR::null();
                args.WebMessageAsJson(&mut json)?;
                let json = take_pwstr(json);
                if json.len() > 1024 * 1024 { return Ok(()); }
                let Ok(v) = serde_json::from_str::<serde_json::Value>(&json) else { return Ok(()) };
                if v["type"] == "sq.scroll" {
                    if let (Some(x),Some(y))=(v["x"].as_f64(),v["y"].as_f64()) {
                        if x.is_finite() && y.is_finite() && (0.0..=1e8).contains(&x) && (0.0..=1e8).contains(&y) { push(Event::Scroll(id,source,[x,y])); }
                    }
                    return Ok(());
                }
                if v["type"] == "sq.rest.result" {
                    if let (Some(epoch), Some(discard), Some(safe)) = (v["epoch"].as_u64(), v["discard"].as_bool(), v["safe"].as_bool()) { push(Event::SleepChecked(id, epoch, discard, safe)); }
                    return Ok(());
                }
                if url::is_internal(&source) {
                    push(Event::WebMessage(id, source, json));
                    return Ok(());
                }
                if v["type"].as_str().is_some_and(|t| t.starts_with("pw.")) {
                    push(Event::Password(id, None, source, json));
                } else if v["type"] == "sq.cosmetic" {
                    // Herhangi bir sayfadan gelebilir: yalnızca sınırlı sayıda metin kabul edilir.
                    let names = |k: &str| -> Vec<String> {
                        v[k].as_array()
                            .map(|a| a.iter().take(2000).filter_map(|x| x.as_str().filter(|s| s.len() < 200).map(str::to_string)).collect())
                            .unwrap_or_default()
                    };
                    push(Event::Cosmetic(id, names("classes"), names("ids")));
                } else if source.starts_with(STORE_ORIGIN) {
                    // Mağazadan yalnızca "kur" isteği kabul edilir.
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&json) {
                        if v["type"] == "cws.install" {
                            if let Some(ext) = v["id"].as_str().filter(|s| s.len() == 32) {
                                push(Event::StoreInstall(ext.to_string()));
                            }
                        }
                    }
                }
                Ok(())
            })),
            &mut token,
        )?;
        if let Ok(v15) = view.cast::<ICoreWebView2_15>() {
            v15.add_FaviconChanged(
                &FaviconChangedEventHandler::create(Box::new(move |_, _| {
                    push(Event::FaviconChanged(id));
                    Ok(())
                })),
                &mut token,
            )?;
        }
        ctrl.add_ZoomFactorChanged(
            &ZoomFactorChangedEventHandler::create(Box::new(move |_, _| {
                push(Event::Zoom(id));
                Ok(())
            })),
            &mut token,
        )?;
        // Çerçeveler (iframe): Apple, Microsoft gibi siteler giriş formunu iframe içinde açar;
        // şifre yöneticisi oradan da mesaj alır ve yanıtı aynı çerçeveye gönderir.
        if let Ok(v4) = view.cast::<ICoreWebView2_4>() {
            v4.add_FrameCreated(
                &FrameCreatedEventHandler::create(Box::new(move |_, args| {
                    let Some(args) = args else { return Ok(()) };
                    let frame = args.Frame()?;
                    let Ok(f2) = frame.cast::<ICoreWebView2Frame2>() else { return Ok(()) };
                    let mut t = Default::default();
                    f2.add_WebMessageReceived(
                        &FrameWebMessageReceivedEventHandler::create(Box::new(move |frame, args| {
                            let (Some(frame), Some(args)) = (frame, args) else { return Ok(()) };
                            let mut source = PWSTR::null();
                            args.Source(&mut source)?;
                            let mut json = PWSTR::null();
                            args.WebMessageAsJson(&mut json)?;
                            let json = take_pwstr(json);
                            let is_pw = serde_json::from_str::<serde_json::Value>(&json)
                                .ok()
                                .and_then(|v| v["type"].as_str().map(|t| t.starts_with("pw.")))
                                .unwrap_or(false);
                            if is_pw {
                                push(Event::Password(id, Some(frame), take_pwstr(source), json));
                            }
                            Ok(())
                        })),
                        &mut t,
                    )?;
                    Ok(())
                })),
                &mut token,
            )?;
        }
        // İndirmeler kendi göstergemizde ve sayfamızda izlenir; motorun kutusu açılmaz.
        if let Ok(v4) = view.cast::<ICoreWebView2_4>() {
            v4.add_DownloadStarting(
                &DownloadStartingEventHandler::create(Box::new(move |_, args| {
                    let Some(args) = args else { return Ok(()) };
                    if preview { args.SetCancel(true)?; return Ok(()); }
                    args.SetHandled(true)?;
                    push(Event::DownloadStarted(id, args.DownloadOperation()?));
                    Ok(())
                })),
                &mut token,
            )?;
        }

        view.add_NavigationStarting(
            &NavigationStartingEventHandler::create(Box::new(move |sender, args| {
                let mut uri = PWSTR::null();
                if let Some(args) = &args {
                    let _ = args.Uri(&mut uri);
                }
                let uri = take_pwstr(uri);
                if preview && !(uri.starts_with("https://") || uri.starts_with("http://") || preview_file.as_ref().is_some_and(|file| file.split('#').next() == uri.split('#').next())) { if let Some(args) = args { args.SetCancel(true)?; } return Ok(()); }
                // Engelleyici sayacı ve "bu sayfa" bilgisi istekler başlamadan güncellenir.
                crate::adblock::set_page(id, &uri);
                if let Some(view) = sender {
                    set_network_interception(&view, crate::adblock::level_for(&uri) > crate::adblock::OFF)?;
                }
                crate::log::line(&format!("GEZİNME #{id} {uri}"));
                push(Event::NavStarting(id, uri));
                Ok(())
            })),
            &mut token,
        )?;
        view.add_NavigationCompleted(
            &NavigationCompletedEventHandler::create(Box::new(move |_, args| {
                let (mut ok, mut status) = (BOOL::default(), COREWEBVIEW2_WEB_ERROR_STATUS_UNKNOWN);
                if let Some(args) = args {
                    let _ = args.IsSuccess(&mut ok);
                    let _ = args.WebErrorStatus(&mut status);
                }
                push(Event::NavCompleted(id, ok.as_bool(), status));
                Ok(())
            })),
            &mut token,
        )?;
        view.add_SourceChanged(
            &SourceChangedEventHandler::create(Box::new(move |_, _| {
                push(Event::SourceChanged(id));
                Ok(())
            })),
            &mut token,
        )?;
        view.add_DocumentTitleChanged(
            &DocumentTitleChangedEventHandler::create(Box::new(move |_, _| {
                push(Event::TitleChanged(id));
                Ok(())
            })),
            &mut token,
        )?;
        view.add_HistoryChanged(
            &HistoryChangedEventHandler::create(Box::new(move |_, _| {
                push(Event::HistoryChanged(id));
                Ok(())
            })),
            &mut token,
        )?;
        if let (Ok(v11), Ok(env9)) = (view.cast::<ICoreWebView2_11>(), view.cast::<ICoreWebView2_2>().and_then(|v| v.Environment()).and_then(|e| e.cast::<ICoreWebView2Environment9>())) {
            let _ = view.AddScriptToExecuteOnDocumentCreated(w!("document.addEventListener('contextmenu',e=>{window.__sqImagePoint=[e.clientX,e.clientY];},true);"), &AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(|_, _| Ok(()))));
            v11.add_ContextMenuRequested(&ContextMenuRequestedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                let target = args.ContextMenuTarget()?;
                let mut kind = COREWEBVIEW2_CONTEXT_MENU_TARGET_KIND_PAGE;
                target.Kind(&mut kind)?;
                if kind == COREWEBVIEW2_CONTEXT_MENU_TARGET_KIND_IMAGE {
                let item = env9.CreateContextMenuItem(w!("Canlı Metin: resimdeki yazıyı seç"), None, COREWEBVIEW2_CONTEXT_MENU_ITEM_KIND_COMMAND)?;
                let mut token = 0;
                item.add_CustomItemSelected(&CustomItemSelectedEventHandler::create(Box::new(move |_, _| { push(Event::OcrRequested(id)); Ok(()) })), &mut token)?;
                args.MenuItems()?.InsertValueAtIndex(0, &item)?;
                }
                if let Ok(request)=ContextRequest::new(&args){push(Event::ContextMenu(id,Box::new(request)));}
                Ok(())
            })), &mut token)?;
        }
        view.add_NewWindowRequested(
            &NewWindowRequestedEventHandler::create(Box::new(move |_, args| {
                if let Some(args) = args {
                    if preview { args.SetHandled(true)?; return Ok(()); }
                    let mut uri = PWSTR::null();
                    args.Uri(&mut uri)?;
                    let target = take_pwstr(uri);
                    let name = args.cast::<ICoreWebView2NewWindowRequestedEventArgs2>().ok().map(|a| string(|p| a.Name(p))).unwrap_or_default();
                    let initiated = flag(|b| args.IsUserInitiated(b));
                    if name == "_sqywein_preview" && initiated {
                        args.SetHandled(true)?;
                        push(Event::LinkPreview(id, target)); return Ok(());
                    }
                    let deferral = args.GetDeferral()?;
                    args.SetHandled(true)?;
                    push(Event::NewWindow(id, target, Box::new(WindowRequest { args, deferral: Some(deferral) })));
                }
                Ok(())
            })),
            &mut token,
        )?;
        view.add_WindowCloseRequested(&WindowCloseRequestedEventHandler::create(Box::new(move |_, _| { push(Event::CloseRequested(id)); Ok(()) })), &mut token)?;
        if let Ok(v18) = view.cast::<ICoreWebView2_18>() {
            v18.add_LaunchingExternalUriScheme(&LaunchingExternalUriSchemeEventHandler::create(Box::new(move |_, args| {
                if preview { if let Some(args) = args { args.SetCancel(true)?; } return Ok(()); }
                // WebView2'nin yerleşik onayını/Windows protokol işleyicisini koru.
                push(Event::ExternalLaunch(id)); Ok(())
            })), &mut token)?;
        }
        view.add_ProcessFailed(
            &ProcessFailedEventHandler::create(Box::new(move |_, args| {
                let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED;
                if let Some(args) = args {
                    let _ = args.ProcessFailedKind(&mut kind);
                }
                push(Event::ProcessFailed(id, kind));
                Ok(())
            })),
            &mut token,
        )?;
        view.add_ContainsFullScreenElementChanged(
            &ContainsFullScreenElementChangedEventHandler::create(Box::new(move |_, _| {
                push(Event::FullScreen(id));
                Ok(())
            })),
            &mut token,
        )?;

        // Sayfa odaktayken de Sqywein kısayolları çalışsın.
        ctrl.add_AcceleratorKeyPressed(
            &AcceleratorKeyPressedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                let mut kind = COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN;
                args.KeyEventKind(&mut kind)?;
                if kind != COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN && kind != COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN {
                    return Ok(());
                }
                let mut vk = 0u32;
                args.VirtualKey(&mut vk)?;
                if (id == u32::MAX - 1 && vk == 0x1B) || crate::keys::command(vk, crate::keys::modifiers(), false).is_some() {
                    args.SetHandled(true)?;
                    push(Event::Shortcut(id, vk));
                }
                Ok(())
            })),
            &mut token,
        )?;

        Ok(view)
    }
}

pub fn string(f: impl FnOnce(&mut PWSTR) -> Result<()>) -> String {
    let mut p = PWSTR::null();
    match f(&mut p) {
        Ok(()) => take_pwstr(p),
        Err(_) => String::new(),
    }
}

pub fn flag(f: impl FnOnce(&mut BOOL) -> Result<()>) -> bool {
    let mut b = BOOL::default();
    f(&mut b).is_ok() && b.as_bool()
}

const REST_GUARD: &str = r#"(() => {
  if(window===window.top && /^https?:$/.test(location.protocol)) {
    let timer=0;
    const report=()=>{clearTimeout(timer);timer=0;try{chrome.webview.postMessage({type:'sq.scroll',x:Math.max(0,scrollX),y:Math.max(0,scrollY)});}catch{}};
    addEventListener('scroll',()=>{if(!timer)timer=setTimeout(report,1500);},{passive:true});
    addEventListener('pagehide',report);addEventListener('visibilitychange',()=>{if(document.hidden)report();});
  }
  let edited = false, capture = false, unload = false, uploads = 0;
  const listen = window.addEventListener;
  window.addEventListener = function(type,...args) { if(type==='beforeunload')unload=true; return listen.call(this,type,...args); };
  // Track requests without reading RequestInit getters or changing native arguments.
  const fetch = window.fetch;
  window.fetch = function(...args) {
    uploads++;
    let result;try{result=Reflect.apply(fetch,this,args);}catch(error){uploads--;throw error;}
    return result.then(value=>{uploads--;return value;},error=>{uploads--;throw error;});
  };
  const open = XMLHttpRequest.prototype.open, send = XMLHttpRequest.prototype.send;
  const pending = new WeakMap();
  const add = EventTarget.prototype.addEventListener, remove = EventTarget.prototype.removeEventListener;
  XMLHttpRequest.prototype.open = function(...args) {
    const previous=[...(pending.get(this)||[])];
    const result=Reflect.apply(open,this,args);
    // Reopening an active XHR may end it without a loadend event.
    for(const finish of previous)finish();
    return result;
  };
  XMLHttpRequest.prototype.send = function(...args) {
    let active=true;const xhr=this;
    const finish=()=>{if(!active)return;active=false;uploads--;remove.call(xhr,'loadend',finish);pending.get(xhr)?.delete(finish);};
    add.call(xhr,'loadend',finish,{once:true});
    const requests=pending.get(xhr)||new Set();requests.add(finish);pending.set(xhr,requests);uploads++;
    try{return Reflect.apply(send,xhr,args);}catch(error){finish();throw error;}
  };
  document.addEventListener('input', () => { edited = true; }, true);
  document.addEventListener('change', () => { edited = true; }, true);
  const liveTracks = new Set(), peers = new Set(), connections = new Set();
  for (const name of ['WebSocket','EventSource']) if (window[name]) {
    const Original = window[name];
    window[name] = new Proxy(Original, {construct(target,args,newTarget) {
      const connection=Reflect.construct(target,args,newTarget);connections.add(connection);
      const release=()=>{if(connection.readyState===connection.CLOSED)connections.delete(connection);};
      connection.addEventListener?.('close',release,{once:true});
      connection.addEventListener?.('error',release);
      const close=connection.close;
      connection.close=function(...args){try{return close.apply(this,args);}finally{if(this.readyState===this.CLOSED)connections.delete(this);}};
      return connection;
    }});
  }
  let captureRequests = 0;
  if (navigator.mediaDevices) for (const name of ['getUserMedia','getDisplayMedia']) {
    const original = navigator.mediaDevices[name];
    if (original) navigator.mediaDevices[name] = function(...args) {
      captureRequests++;
      let result;try{result=original.apply(this,args);}catch(error){captureRequests--;throw error;}
      return result.then(stream=>{if(stream.getTracks)for(const track of stream.getTracks()){
        liveTracks.add(track);track.addEventListener?.('ended',()=>liveTracks.delete(track),{once:true});
        const stop=track.stop;
        if(stop)track.stop=function(...args){try{return stop.apply(this,args);}finally{if(this.readyState==='ended')liveTracks.delete(this);}};
      }else capture=true;return stream;}).finally(()=>captureRequests--);
    };
  }
  if (window.RTCPeerConnection) {
    const Original = window.RTCPeerConnection;
    window.RTCPeerConnection = new Proxy(Original, {construct(target,args,newTarget) {
      const peer=Reflect.construct(target,args,newTarget);peers.add(peer);
      const release=()=>{if(peer.signalingState==='closed'||peer.connectionState==='closed')peers.delete(peer);};
      peer.addEventListener('connectionstatechange',release);
      const close=peer.close;
      peer.close=function(...args){try{return close.apply(this,args);}finally{if(this.signalingState==='closed')peers.delete(this);}};
      return peer;
    }});
  }
  const localSafe = () => {
    if(document.querySelector('#challenge-form,#cf-challenge-running,script[src*="/cdn-cgi/challenge-platform/"]'))return false;
    for(const track of liveTracks)if(track.readyState==='ended')liveTracks.delete(track);
    for(const peer of peers)if(peer.signalingState==='closed' || peer.connectionState==='closed')peers.delete(peer);
    for(const connection of connections)if(connection.readyState===connection.CLOSED)connections.delete(connection);
    return !edited && !capture && !unload && uploads === 0 && captureRequests === 0 && !liveTracks.size && !peers.size &&
    !connections.size && !window.onbeforeunload && ![...document.querySelectorAll('video,audio')].some(m => !m.paused && !m.ended);
  };
  let serial = 0;
  const inspect = async () => {
    if(!localSafe())return false;
    const children=[...document.querySelectorAll('iframe,frame')];
    if(typeof __sqVerificationURL==='function' && children.some(frame=>__sqVerificationURL(frame.src)))return false;
    const results=await Promise.all(children.map(frame=>new Promise(resolve=>{
      const child=frame.contentWindow;if(!child){resolve(false);return;}
      const request=`${Date.now()}-${++serial}-${Math.random()}`;
      let timer;
      const finish=safe=>{clearTimeout(timer);window.removeEventListener('message',receive);resolve(safe);};
      const receive=event=>{if(event.source===child && event.data?.type==='__sqRestReply' && event.data.request===request)finish(event.data.safe===true);};
      listen.call(window,'message',receive);
      timer=setTimeout(()=>finish(false),1200);
      child.postMessage({type:'__sqRestQuery',request},'*');
    })));
    return localSafe() && results.every(Boolean);
  };
  listen.call(window,'message',event=>{
    if(event.source!==window.parent || event.source===window || event.data?.type!=='__sqRestQuery' || typeof event.data.request!=='string' || event.data.request.length>100)return;
    const request=event.data.request, parent=event.source;
    inspect().then(safe=>parent.postMessage({type:'__sqRestReply',request,safe},'*'));
  });
  Object.defineProperty(window,'__sqCheckRest',{value:inspect});
  Object.defineProperty(window,'__sqCanRest',{get:()=>localSafe() && !document.querySelector('iframe,frame')});
})();"#;

pub fn check_rest(view: &ICoreWebView2, id: u32, epoch: u64, discard: bool) {
    wake(view);
    let script = format!("(()=>{{const done=safe=>window.chrome.webview.postMessage({{type:'sq.rest.result',epoch:{epoch},discard:{discard},safe:!!safe}});if(typeof window.__sqCheckRest==='function')window.__sqCheckRest().then(done,()=>done(false));else done(false);}})();");
    let handler = ExecuteScriptCompletedHandler::create(Box::new(move |result, _| {
        if result.is_err() { push(Event::SleepChecked(id, epoch, discard, false)); }
        Ok(())
    }));
    unsafe {
        if view.ExecuteScript(&HSTRING::from(script), &handler).is_err() {
            push(Event::SleepChecked(id, epoch, discard, false));
        }
    }
}

/// Arka plandaki sekme: düşük bellek hedefi ve dondurma.
pub fn doze(view: &ICoreWebView2, id: u32, epoch: u64) {
    unsafe {
        // TrySuspend sets LOW itself; do not mix the two mechanisms. A hidden
        // tab that cannot suspend still benefits from the existing LOW target.
        if let Ok(v3) = view.cast::<ICoreWebView2_3>() {
            let result = v3.TrySuspend(&TrySuspendCompletedHandler::create(Box::new(move |result, success| {
                push(Event::Suspended(id, epoch, result.is_ok() && success));
                Ok(())
            })));
            if result.is_err() { push(Event::Suspended(id, epoch, false)); }
        } else {
            push(Event::Suspended(id, epoch, false));
        }
    }
}

pub fn wake(view: &ICoreWebView2) {
    unsafe {
        if let Ok(v3) = view.cast::<ICoreWebView2_3>() {
            let _ = v3.Resume();
        }
        if let Ok(v19) = view.cast::<ICoreWebView2_19>() {
            let _ = v19.SetMemoryUsageTargetLevel(COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL);
        }
    }
}

pub fn set_low_memory(view: &ICoreWebView2, low: bool) {
    unsafe {
        if let Ok(v19) = view.cast::<ICoreWebView2_19>() {
            let _ = v19.SetMemoryUsageTargetLevel(if low {
                COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW
            } else {
                COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL
            });
        }
    }
}

pub fn plays_audio(view: &ICoreWebView2) -> bool {
    view.cast::<ICoreWebView2_8>()
        .map(|v8| flag(|b| unsafe { v8.IsDocumentPlayingAudio(b) }))
        .unwrap_or(false)
}

#[allow(dead_code)] // RAM göstergesi geri gelince kullanılacak.
/// Motorun tüm süreçlerinin kimlikleri (tarayıcı, sayfa, GPU, yardımcılar).
pub fn process_ids(env: &ICoreWebView2Environment) -> Vec<u32> {
    let mut ids = Vec::new();
    unsafe {
        let Ok(env8) = env.cast::<ICoreWebView2Environment8>() else { return ids };
        let Ok(list) = env8.GetProcessInfos() else { return ids };
        let mut count = 0u32;
        if list.Count(&mut count).is_err() {
            return ids;
        }
        for i in 0..count {
            if let Ok(info) = list.GetValueAtIndex(i) {
                let mut pid = 0i32;
                if info.ProcessId(&mut pid).is_ok() {
                    ids.push(pid as u32);
                }
            }
        }
    }
    ids
}

/// Kullanıcıya gösterilecek hata; `None` ise ekran değişmez (ör. iptal edilen yükleme, indirme).
pub fn describe_error(status: COREWEBVIEW2_WEB_ERROR_STATUS) -> Option<&'static str> {
    Some(match status {
        COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED
        | COREWEBVIEW2_WEB_ERROR_STATUS_CONNECTION_ABORTED
        | COREWEBVIEW2_WEB_ERROR_STATUS_VALID_AUTHENTICATION_CREDENTIALS_REQUIRED
        | COREWEBVIEW2_WEB_ERROR_STATUS_VALID_PROXY_AUTHENTICATION_REQUIRED => return None,
        COREWEBVIEW2_WEB_ERROR_STATUS_HOST_NAME_NOT_RESOLVED => "Bu adres bulunamadı. Yazımını kontrol et.",
        COREWEBVIEW2_WEB_ERROR_STATUS_DISCONNECTED => "İnternet bağlantısı yok. Bağlantını kontrol edip yeniden dene.",
        COREWEBVIEW2_WEB_ERROR_STATUS_TIMEOUT => "Site zamanında yanıt vermedi.",
        COREWEBVIEW2_WEB_ERROR_STATUS_CANNOT_CONNECT
        | COREWEBVIEW2_WEB_ERROR_STATUS_CONNECTION_RESET
        | COREWEBVIEW2_WEB_ERROR_STATUS_SERVER_UNREACHABLE => "Siteye bağlanılamadı. Site kapalı olabilir.",
        COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_COMMON_NAME_IS_INCORRECT
        | COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_EXPIRED
        | COREWEBVIEW2_WEB_ERROR_STATUS_CLIENT_CERTIFICATE_CONTAINS_ERRORS
        | COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_REVOKED
        | COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_IS_INVALID => {
            "Bu sitenin güvenlik sertifikası geçersiz, bu yüzden site açılmadı."
        }
        _ => "Sayfa yüklenirken bir sorun oluştu.",
    })
}

pub fn apply_color_scheme(view: &ICoreWebView2) {
    if let Some(profile) = profile(view) { unsafe {
        let _ = profile.SetPreferredColorScheme(if crate::theme::is_dark() { COREWEBVIEW2_PREFERRED_COLOR_SCHEME_DARK } else { COREWEBVIEW2_PREFERRED_COLOR_SCHEME_LIGHT });
    } }
}

pub fn apply_tracking(view: &ICoreWebView2, level: &str) {
    let level = match level {
        "basic" => COREWEBVIEW2_TRACKING_PREVENTION_LEVEL_BASIC,
        "strict" => COREWEBVIEW2_TRACKING_PREVENTION_LEVEL_STRICT,
        _ => COREWEBVIEW2_TRACKING_PREVENTION_LEVEL_BALANCED,
    };
    if let Some(p3) = profile(view).and_then(|p| p.cast::<ICoreWebView2Profile3>().ok()) {
        unsafe { let _ = p3.SetPreferredTrackingPreventionLevel(level); }
    }
}

pub fn profile(view: &ICoreWebView2) -> Option<ICoreWebView2Profile> {
    let v13 = view.cast::<ICoreWebView2_13>().ok()?;
    unsafe { v13.Profile().ok() }
}

pub fn request_favicon(view: &ICoreWebView2, id: u32) {
    let Ok(v15) = view.cast::<ICoreWebView2_15>() else { return };
    let handler = GetFaviconCompletedHandler::create(Box::new(move |result, stream| {
        let bytes = match (result.is_ok(), stream) {
            (true, Some(s)) => read_stream(&s),
            _ => Vec::new(),
        };
        let img = crate::image::from_bytes(&bytes, 32);
        push(Event::Favicon(id, img, bytes));
        Ok(())
    }));
    unsafe { let _ = v15.GetFavicon(COREWEBVIEW2_FAVICON_IMAGE_FORMAT_PNG, &handler); }
}

pub fn post_json(view: &ICoreWebView2, json: &str) {
    unsafe { let _ = view.PostWebMessageAsJson(&HSTRING::from(json)); }
}

pub fn run_script(view: &ICoreWebView2, id: u32, script: &str) {
    let handler = ExecuteScriptCompletedHandler::create(Box::new(move |_, result| {
        push(Event::Script(id, result));
        Ok(())
    }));
    unsafe { let _ = view.ExecuteScript(&HSTRING::from(script), &handler); }
}

/// Tarama verilerini temizler: "history", "cookies", "cache".
pub fn clear_data(view: &ICoreWebView2, kinds: &[String], owner: String, tab: Option<u32>) {
    let mut k = COREWEBVIEW2_BROWSING_DATA_KINDS(0);
    for kind in kinds {
        k.0 |= match kind.as_str() {
            "history" => COREWEBVIEW2_BROWSING_DATA_KINDS_BROWSING_HISTORY.0 | COREWEBVIEW2_BROWSING_DATA_KINDS_DOWNLOAD_HISTORY.0,
            "cookies" => COREWEBVIEW2_BROWSING_DATA_KINDS_COOKIES.0 | COREWEBVIEW2_BROWSING_DATA_KINDS_ALL_DOM_STORAGE.0,
            "cache" => COREWEBVIEW2_BROWSING_DATA_KINDS_DISK_CACHE.0,
            _ => 0,
        };
    }
    if let Some(p2) = profile(view).and_then(|p| p.cast::<ICoreWebView2Profile2>().ok()) {
        let handler = ClearBrowsingDataCompletedHandler::create(Box::new(move |result| { push(Event::DataCleared(owner.clone(), tab, result.is_ok())); Ok(()) }));
        unsafe { let _ = p2.ClearBrowsingData(k, &handler); }
    }
}

// ---------- Uzantılar ----------

pub fn list_extensions(view: &ICoreWebView2) {
    let Some(p7) = profile(view).and_then(|p| p.cast::<ICoreWebView2Profile7>().ok()) else {
        push(Event::Extensions(Vec::new()));
        return;
    };
    let handler = ProfileGetBrowserExtensionsCompletedHandler::create(Box::new(|result, list| {
        let mut out = Vec::new();
        if let (true, Some(list)) = (result.is_ok(), list) {
            let mut count = 0u32;
            unsafe {
                let _ = list.Count(&mut count);
                for i in 0..count {
                    let Ok(ext) = list.GetValueAtIndex(i) else { continue };
                    let id = string(|p| ext.Id(p));
                    let name = string(|p| ext.Name(p));
                    let enabled = flag(|b| ext.IsEnabled(b));
                    out.push(ExtensionInfo { id, name, enabled, ext });
                }
            }
        }
        push(Event::Extensions(out));
        Ok(())
    }));
    unsafe { let _ = p7.GetBrowserExtensions(&handler); }
}

pub fn add_extension(view: &ICoreWebView2, folder: &std::path::Path) {
    let Some(p7) = profile(view).and_then(|p| p.cast::<ICoreWebView2Profile7>().ok()) else {
        push(Event::ExtensionAdded(None));
        return;
    };
    let handler = ProfileAddBrowserExtensionCompletedHandler::create(Box::new(|result, ext| {
        push(Event::ExtensionAdded(if result.is_ok() { ext } else { None }));
        Ok(())
    }));
    unsafe { if p7.AddBrowserExtension(&HSTRING::from(folder.as_os_str()), &handler).is_err() { push(Event::ExtensionAdded(None)); } }
}

pub fn enable_extension(ext: &ICoreWebView2BrowserExtension, on: bool) {
    let handler = BrowserExtensionEnableCompletedHandler::create(Box::new(|_| Ok(())));
    unsafe { let _ = ext.Enable(on, &handler); }
}

pub fn remove_extension(ext: &ICoreWebView2BrowserExtension) {
    let handler = BrowserExtensionRemoveCompletedHandler::create(Box::new(|_| Ok(())));
    unsafe { let _ = ext.Remove(&handler); }
}

// ---------- İndirmeler ----------

pub fn watch_download(op: &ICoreWebView2DownloadOperation, id: u32) {
    let mut token = Default::default();
    unsafe {
        let _ = op.add_BytesReceivedChanged(
            &BytesReceivedChangedEventHandler::create(Box::new(move |_, _| {
                push(Event::DownloadChanged(id));
                Ok(())
            })),
            &mut token,
        );
        let _ = op.add_StateChanged(
            &StateChangedEventHandler::create(Box::new(move |_, _| {
                push(Event::DownloadChanged(id));
                Ok(())
            })),
            &mut token,
        );
    }
}

/// (durum, alınan, toplam)
pub fn download_progress(op: &ICoreWebView2DownloadOperation) -> (&'static str, u64, u64) {
    unsafe {
        let mut state = COREWEBVIEW2_DOWNLOAD_STATE_IN_PROGRESS;
        let _ = op.State(&mut state);
        let (mut got, mut total) = (0i64, 0i64);
        let _ = op.BytesReceived(&mut got);
        let _ = op.TotalBytesToReceive(&mut total);
        let status = match state {
            COREWEBVIEW2_DOWNLOAD_STATE_COMPLETED => "done",
            COREWEBVIEW2_DOWNLOAD_STATE_INTERRUPTED => {
                let mut reason = COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_NONE;
                let _ = op.InterruptReason(&mut reason);
                // Duraklatılan indirme "kesintili ama sürdürülebilir" görünür.
                if reason == COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_CANCELED {
                    "canceled"
                } else if flag(|b| op.CanResume(b)) {
                    "paused"
                } else {
                    "failed"
                }
            }
            _ => "progress",
        };
        (status, got.max(0) as u64, total.max(0) as u64)
    }
}

fn read_stream(stream: &IStream) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let mut read = 0u32;
        let hr = unsafe { stream.Read(buf.as_mut_ptr() as _, buf.len() as u32, Some(&mut read)) };
        if hr.is_err() || read == 0 || out.len() > 512 * 1024 {
            break;
        }
        out.extend_from_slice(&buf[..read as usize]);
    }
    out
}

// ---------- Çerezler ----------

/// Oturum çerezlerini (süresiz olanları) toplar; sonuç `Event::Cookies` ile gelir.
pub fn snapshot_session_cookies(view: &ICoreWebView2, profile: String, generation: u64) -> bool {
    let Ok(manager) = view.cast::<ICoreWebView2_2>().and_then(|v| unsafe { v.CookieManager() }) else { return false };
    let handler = GetCookiesCompletedHandler::create(Box::new(move |result, list| {
        if result.is_err() || list.is_none() {
            push(Event::Cookies(profile.clone(), generation, None));
            return Ok(());
        }
        let mut out = Vec::new();
        if let (true, Some(list)) = (result.is_ok(), list) {
            let mut count = 0u32;
            unsafe {
                let _ = list.Count(&mut count);
                for i in 0..count {
                    let Ok(c) = list.GetValueAtIndex(i) else { continue };
                    if !flag(|b| c.IsSession(b)) {
                        continue; // Süreli çerezleri motor zaten diske yazıyor.
                    }
                    let mut same = COREWEBVIEW2_COOKIE_SAME_SITE_KIND_LAX;
                    let _ = c.SameSite(&mut same);
                    out.push(CookieData {
                        name: string(|p| c.Name(p)),
                        value: string(|p| c.Value(p)),
                        domain: string(|p| c.Domain(p)),
                        path: string(|p| c.Path(p)),
                        http_only: flag(|b| c.IsHttpOnly(b)),
                        secure: flag(|b| c.IsSecure(b)),
                        same_site: same.0,
                    });
                }
            }
        }
        push(Event::Cookies(profile.clone(), generation, Some(out)));
        Ok(())
    }));
    unsafe { manager.GetCookies(&HSTRING::new(), &handler).is_ok() }
}

/// Kayıtlı oturum çerezlerini geri koyar (sayfa açılmadan önce).
pub fn restore_cookies(view: &ICoreWebView2, cookies: &[CookieData]) {
    let Ok(manager) = view.cast::<ICoreWebView2_2>().and_then(|v| unsafe { v.CookieManager() }) else { return };
    for c in cookies {
        unsafe {
            let Ok(cookie) = manager.CreateCookie(&HSTRING::from(&c.name), &HSTRING::from(&c.value), &HSTRING::from(&c.domain), &HSTRING::from(&c.path)) else {
                continue;
            };
            let _ = cookie.SetIsHttpOnly(c.http_only);
            let _ = cookie.SetIsSecure(c.secure);
            let _ = cookie.SetSameSite(COREWEBVIEW2_COOKIE_SAME_SITE_KIND(c.same_site));
            let _ = manager.AddOrUpdateCookie(&cookie);
        }
    }
}

const STORE_ORIGIN: &str = "https://chromewebstore.google.com/";

/// Chrome Web Mağazası'nda "Chrome'a ekle" düğmesini "Sqywein'e ekle" yapar ve
/// tıklanınca kurulumu Sqywein'e yaptırır. Mağazanın kendi kurulumu WebView2'de
/// çalışmadığı için ("Download interrupted") bu gerekli.
const STORE_SCRIPT: &str = r#"(() => {
  if (location.hostname !== 'chromewebstore.google.com' || !window.chrome || !window.chrome.webview) return;
  const ADD = /chrome['’]?a ekle|add to chrome|sqywein['’]?e ekle/i;
  const id = () => { const m = location.pathname.match(/\/detail\/(?:[^/]+\/)?([a-p]{32})/); return m && m[1]; };
  document.addEventListener('click', e => {
    const b = e.target.closest && e.target.closest('button');
    if (!b || !ADD.test(b.textContent || '') || !id()) return;
    e.preventDefault();
    e.stopImmediatePropagation();
    window.chrome.webview.postMessage({ type: 'cws.install', id: id() });
  }, true);
  const relabel = () => {
    for (const n of document.querySelectorAll('button, button *')) {
      if (n.childElementCount === 0 && /chrome['’]?a ekle|add to chrome/i.test(n.textContent || '')) n.textContent = "Sqywein'e ekle";
    }
  };
  new MutationObserver(relabel).observe(document, { subtree: true, childList: true });
})();"#;

/// İndirmeler kullanıcının "İndirilenler" klasörüne gider.
pub fn set_download_folder(view: &ICoreWebView2) {
    use windows::Win32::UI::Shell::{FOLDERID_Downloads, SHGetKnownFolderPath, KF_FLAG_DEFAULT};
    let Some(p) = profile(view) else { return };
    unsafe {
        let Ok(path) = SHGetKnownFolderPath(&FOLDERID_Downloads, KF_FLAG_DEFAULT, None) else { return };
        let folder = take_pwstr(path);
        if !folder.is_empty() {
            let _ = p.SetDefaultDownloadFolderPath(&HSTRING::from(folder));
        }
    }
}

/// Belge oluşurken çalışacak betik ekler; kimliği `Event::ScriptAdded` ile gelir.
pub fn add_document_script(view: &ICoreWebView2, tab: u32, slot: u8, generation: u64, script: &str) {
    let handler = AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(move |result, id| {
        if result.is_ok() {
            push(Event::ScriptAdded(tab, slot, generation, id));
        }
        Ok(())
    }));
    unsafe { let _ = view.AddScriptToExecuteOnDocumentCreated(&HSTRING::from(crate::compat::guard_script(script)), &handler); }
}

pub fn remove_document_script(view: &ICoreWebView2, id: &str) {
    unsafe { let _ = view.RemoveScriptToExecuteOnDocumentCreated(&HSTRING::from(id)); }
}

pub fn execute(view: &ICoreWebView2, script: &str) {
    let handler = ExecuteScriptCompletedHandler::create(Box::new(|_, _| Ok(())));
    unsafe { let _ = view.ExecuteScript(&HSTRING::from(script), &handler); }
}

/// Permission exceptions come from WebView2's real profile store.
pub fn list_permissions(view: &ICoreWebView2, tab: u32) {
    let Some(p) = profile(view).and_then(|p| p.cast::<ICoreWebView2Profile4>().ok()) else { return };
    let handler = GetNonDefaultPermissionSettingsCompletedHandler::create(Box::new(move |result, list| {
        let mut items = Vec::new();
        if let (true, Some(list)) = (result.is_ok(), list) { unsafe {
            let mut count = 0; let _ = list.Count(&mut count);
            for i in 0..count {
                if let Ok(item) = list.GetValueAtIndex(i) {
                    let mut kind = COREWEBVIEW2_PERMISSION_KIND_UNKNOWN_PERMISSION;
                    let mut state = COREWEBVIEW2_PERMISSION_STATE_DEFAULT;
                    let _ = item.PermissionKind(&mut kind); let _ = item.PermissionState(&mut state);
                    let origin = string(|p| item.PermissionOrigin(p));
                    items.push(serde_json::json!({"origin":origin,"kind":kind.0,"state":state.0}));
                }
            }
        }}
        push(Event::PageReply(tab, serde_json::json!({"type":"permissions.list","items":items}).to_string()));
        Ok(())
    }));
    unsafe { let _ = p.GetNonDefaultPermissionSettings(&handler); }
}
pub fn set_permission(view: &ICoreWebView2, tab: u32, origin: &str, kind: i32, state: i32) {
    let Some(p) = profile(view).and_then(|p| p.cast::<ICoreWebView2Profile4>().ok()) else { return };
    let v = view.clone();
    let handler = SetPermissionStateCompletedHandler::create(Box::new(move |result| {
        if result.is_ok() { list_permissions(&v, tab); }
        Ok(())
    }));
    unsafe { let _ = p.SetPermissionState(COREWEBVIEW2_PERMISSION_KIND(kind), &HSTRING::from(origin), COREWEBVIEW2_PERMISSION_STATE(state), &handler); }
}

pub fn site_permissions(view:&ICoreWebView2,id:u32,epoch:u64,origin:String) {
    let Some(p)=profile(view).and_then(|p|p.cast::<ICoreWebView2Profile4>().ok()) else { return };
    let handler=GetNonDefaultPermissionSettingsCompletedHandler::create(Box::new(move |result,list| {
        let mut items=Vec::new();
        if let (true,Some(list))=(result.is_ok(),list) { unsafe {
            let mut count=0; list.Count(&mut count)?;
            for i in 0..count { if let Ok(item)=list.GetValueAtIndex(i) {
                if crate::passwords::origin(&string(|p|item.PermissionOrigin(p))).as_deref()!=Some(origin.as_str()) { continue; }
                let mut kind=COREWEBVIEW2_PERMISSION_KIND_UNKNOWN_PERMISSION; let mut state=COREWEBVIEW2_PERMISSION_STATE_DEFAULT;
                item.PermissionKind(&mut kind)?;item.PermissionState(&mut state)?;
                items.push(serde_json::json!({"kind":kind.0,"state":state.0}));
            }}
        }}
        push(Event::SitePermissions(id,epoch,origin.clone(),serde_json::json!(items))); Ok(())
    }));
    unsafe { let _=p.GetNonDefaultPermissionSettings(&handler); }
}

pub fn set_site_permission(view:&ICoreWebView2,id:u32,epoch:u64,origin:String,kind:i32,state:i32) {
    let Some(p)=profile(view).and_then(|p|p.cast::<ICoreWebView2Profile4>().ok()) else { return };
    let v=view.clone(); let o=origin.clone();
    let handler=SetPermissionStateCompletedHandler::create(Box::new(move |result| { if result.is_ok() { site_permissions(&v,id,epoch,o.clone()); } Ok(()) }));
    unsafe { let _=p.SetPermissionState(COREWEBVIEW2_PERMISSION_KIND(kind),&HSTRING::from(origin),COREWEBVIEW2_PERMISSION_STATE(state),&handler); }
}

pub fn clear_site(view:&ICoreWebView2,profile:String,id:u32,epoch:u64,origin:String) {
    let params=serde_json::json!({"origin":origin,"storageTypes":"cookies,local_storage,indexeddb,websql,service_workers,cache_storage,file_systems"}).to_string();
    let p=profile.clone(); let o=origin.clone();
    let handler=CallDevToolsProtocolMethodCompletedHandler::create(Box::new(move |result,_| { push(Event::SiteCleared(p.clone(),id,epoch,o.clone(),result.is_ok())); Ok(()) }));
    if unsafe { view.CallDevToolsProtocolMethod(w!("Storage.clearDataForOrigin"),&HSTRING::from(params),&handler) }.is_err() { push(Event::SiteCleared(profile,id,epoch,origin,false)); }
}

pub fn set_muted(view: &ICoreWebView2, muted: bool) {
    if let Ok(v) = view.cast::<ICoreWebView2_8>() { unsafe { let _ = v.SetIsMuted(muted); } }
}

/// Capture only on user request, without waking or recreating discarded views.
pub fn capture_thumbnail(view: &ICoreWebView2, generation: u64, id: u32) {
    // CapturePreview may never complete for a hidden controller. CDP can capture
    // its compositor without showing, focusing or waking a suspended tab.
    let snapshot_view = view.clone();
    let metrics = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(move |result, json| {
        let parsed = serde_json::from_str::<serde_json::Value>(&json).ok();
        let viewport = parsed.as_ref().and_then(|v| v.get("cssVisualViewport").or_else(|| v.get("visualViewport")));
        let width = viewport.and_then(|v| v["clientWidth"].as_f64()).unwrap_or(0.0);
        let height = viewport.and_then(|v| v["clientHeight"].as_f64()).unwrap_or(0.0);
        if result.is_err() || width <= 0.0 || height <= 0.0 {
            push(Event::Thumbnail(generation, id, String::new())); return Ok(());
        }
        let x = viewport.and_then(|v| v["pageX"].as_f64()).unwrap_or(0.0);
        let y = viewport.and_then(|v| v["pageY"].as_f64()).unwrap_or(0.0);
        let params = serde_json::json!({"format":"png","fromSurface":true,"captureBeyondViewport":false,"clip":{"x":x,"y":y,"width":width,"height":height,"scale":(400.0 / width.max(height)).min(1.0)}}).to_string();
        let captured = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(move |result, json| {
            let encoded = if result.is_ok() {
                serde_json::from_str::<serde_json::Value>(&json).ok().and_then(|v| v["data"].as_str().filter(|s| s.len() <= 1024 * 1024 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b))).map(str::to_string))
            } else { None };
            push(Event::Thumbnail(generation, id, encoded.map(|s| format!("data:image/png;base64,{s}")).unwrap_or_default())); Ok(())
        }));
        if unsafe { snapshot_view.CallDevToolsProtocolMethod(w!("Page.captureScreenshot"), &HSTRING::from(params), &captured) }.is_err() { push(Event::Thumbnail(generation, id, String::new())); }
        Ok(())
    }));
    if unsafe { view.CallDevToolsProtocolMethod(w!("Page.getLayoutMetrics"), w!("{}"), &metrics) }.is_err() { push(Event::Thumbnail(generation, id, String::new())); }
}

pub fn capture_ocr(view: &ICoreWebView2, id: u32, epoch: u64, request: u64, rect: [f64; 4]) {
    let Some(stream) = (unsafe { SHCreateMemStream(None) }) else { return };
    let output = stream.clone();
    let handler = CapturePreviewCompletedHandler::create(Box::new(move |result| {
        let image = if result.is_ok() {
            unsafe { let _ = output.Seek(0, windows::Win32::System::Com::STREAM_SEEK_SET, None); }
            crate::image::from_stream(&output, 2500).and_then(|image| crate::ocr::crop(image, rect))
        } else { None };
        push(Event::OcrCaptured(id, epoch, request, image)); Ok(())
    }));
    unsafe { let _ = view.CapturePreview(COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG, &stream, &handler); }
}

/// Native menu commands retain their user gesture for activation-gated web APIs.
pub fn evaluate_user_gesture(view: &ICoreWebView2, id: u32, epoch: u64, expression: &str) {
    let params = serde_json::json!({"expression":expression,"awaitPromise":true,"returnByValue":true,"userGesture":true}).to_string();
    let handler = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(move |result, json| {
        let value = if result.is_ok() { serde_json::from_str::<serde_json::Value>(&json).ok().and_then(|v| v["result"].get("value").cloned()) } else { None };
        let mut value = value.unwrap_or_else(|| serde_json::json!({"k":"pip","ok":false,"error":"Görüntü içinde görüntü başlatılamadı."}));
        value["e"] = serde_json::json!(epoch);
        push(Event::Script(id, value.to_string())); Ok(())
    }));
    unsafe { let _ = view.CallDevToolsProtocolMethod(w!("Runtime.evaluate"), &HSTRING::from(params), &handler); }
}
