//! macOS and iOS choose the proxies themselves: CFNetwork, which is below `URLSession`, takes
//! a URL and gives the proxies to try, or a script to ask, which it can also run.

use std::{
    cell::RefCell,
    ffi::c_void,
    ptr::{self, NonNull},
    time::Instant,
};

use objc2_core_foundation::{
    CFArray, CFDictionary, CFError, CFNumber, CFRetained, CFRunLoop, CFRunLoopSource, CFStreamClientContext, CFString, CFType,
    CFURL,
};

use crate::{target::Target, without_script, Error, Proxy, ProxyKind, Result, Route, TIME_LIMIT};

/// `CFProxyAutoConfigurationResultCallback`. There's either an answer or an error.
type OnAnswer = unsafe extern "C-unwind" fn(answer: *mut c_void, proxies: Option<&CFArray>, error: Option<&CFError>);

#[link(name = "CFNetwork", kind = "framework")]
extern "C-unwind" {
    static kCFProxyTypeKey: &'static CFString;
    static kCFProxyHostNameKey: &'static CFString;
    static kCFProxyPortNumberKey: &'static CFString;
    static kCFProxyUsernameKey: &'static CFString;
    static kCFProxyPasswordKey: &'static CFString;
    static kCFProxyAutoConfigurationURLKey: &'static CFString;
    static kCFProxyAutoConfigurationJavaScriptKey: &'static CFString;

    static kCFProxyTypeNone: &'static CFString;
    static kCFProxyTypeHTTP: &'static CFString;
    static kCFProxyTypeHTTPS: &'static CFString;
    static kCFProxyTypeSOCKS: &'static CFString;

    fn CFNetworkCopySystemProxySettings() -> Option<NonNull<CFDictionary>>;
    fn CFNetworkCopyProxiesForURL(url: &CFURL, settings: &CFDictionary) -> Option<NonNull<CFArray>>;
    fn CFNetworkExecuteProxyAutoConfigurationURL(
        script: &CFURL,
        url: &CFURL,
        on_answer: OnAnswer,
        context: &mut CFStreamClientContext,
    ) -> Option<NonNull<CFRunLoopSource>>;
    fn CFNetworkExecuteProxyAutoConfigurationScript(
        script: &CFString,
        url: &CFURL,
        on_answer: OnAnswer,
        context: &mut CFStreamClientContext,
    ) -> Option<NonNull<CFRunLoopSource>>;
}

pub(crate) fn routes(target: &Target) -> Result<Vec<Route>> {
    let url = CFURL::from_string(None, &CFString::from_str(&target.url()), None).ok_or(Error::InvalidUrl)?;
    // SAFETY: the function takes nothing, and passes its result's ownership on.
    let settings = unsafe { CFNetworkCopySystemProxySettings().map(|settings| CFRetained::from_raw(settings)) };
    let Some(settings) = settings else {
        return Ok(Vec::new());
    };
    // SAFETY: these are the settings that the function is made for, and it passes its result's ownership on.
    let proxies = unsafe { CFNetworkCopyProxiesForURL(&url, &settings).map(|proxies| CFRetained::from_raw(proxies)) };
    proxies.map_or_else(|| Ok(Vec::new()), |proxies| routes_in(&proxies, &url))
}

/// Reads one of CFNetwork's lists of proxies, and runs the script if there's one in it.
fn routes_in(proxies: &CFArray, url: &CFURL) -> Result<Vec<Route>> {
    // SAFETY: CFNetwork documents that its lists consist of dictionaries, whose keys are strings.
    let proxies = unsafe { proxies.cast_unchecked::<CFDictionary<CFString, CFType>>() };
    let mut routes = Vec::new();
    let mut failure = None;
    for proxy in proxies {
        // SAFETY: these are constants.
        let (script_url_key, script_key) = unsafe { (kCFProxyAutoConfigurationURLKey, kCFProxyAutoConfigurationJavaScriptKey) };
        if let Some(script) = get(&proxy, script_url_key).map(Script::Url).or_else(|| get(&proxy, script_key).map(Script::Text)) {
            // The script decides. If it can't be run, the rest of this list does.
            match run(&script, url) {
                Ok(answer) => return Ok(answer),
                Err(error) => failure = Some(error),
            }
            continue;
        }
        routes.extend(route(&proxy));
    }
    without_script(failure, routes)
}

/// Reads one entry of such a list. An entry that isn't for HTTP or HTTPS gives `None`.
fn route(proxy: &CFDictionary<CFString, CFType>) -> Option<Route> {
    // SAFETY: these are constants.
    let (kind_key, host_key, port_key, user_key, password_key) =
        unsafe { (kCFProxyTypeKey, kCFProxyHostNameKey, kCFProxyPortNumberKey, kCFProxyUsernameKey, kCFProxyPasswordKey) };
    let (direct, http, https, socks) = unsafe { (kCFProxyTypeNone, kCFProxyTypeHTTP, kCFProxyTypeHTTPS, kCFProxyTypeSOCKS) };

    let text = |key| get::<CFString>(proxy, key).map(|text| text.to_string());
    let kind = get::<CFString>(proxy, kind_key)?;
    let (kind, default_port) = match &*kind {
        kind if kind == direct => return Some(None),
        // "HTTPS" is an HTTP proxy, too: the word means the URLs that it's for.
        kind if kind == http || kind == https => (ProxyKind::Http, 80),
        kind if kind == socks => (ProxyKind::Socks5, 1080),
        _ => return None,
    };
    let port = get::<CFNumber>(proxy, port_key).and_then(|port| u16::try_from(port.as_i64()?).ok());
    Some(Some(Proxy {
        kind,
        host: text(host_key)?,
        port: port.unwrap_or(default_port),
        credentials: text(user_key).map(|user| (user, text(password_key).unwrap_or_default())),
    }))
}

fn get<T: objc2_core_foundation::ConcreteType>(dictionary: &CFDictionary<CFString, CFType>, key: &CFString) -> Option<CFRetained<T>> {
    dictionary.get(key)?.downcast().ok()
}

/// A script that chooses the proxies for a URL ("PAC").
enum Script {
    Url(CFRetained<CFURL>),
    Text(CFRetained<CFString>),
}

/// Runs a script, which CFNetwork may have to download first.
fn run(script: &Script, url: &CFURL) -> Result<Vec<Route>> {
    /// Empty until the script has run.
    type Answer = RefCell<Option<Result<Vec<Route>>>>;

    unsafe extern "C-unwind" fn on_answer(answer: *mut c_void, proxies: Option<&CFArray>, error: Option<&CFError>) {
        // SAFETY: this is the `answer` below, which outlives the source that calls this.
        let answer = unsafe { &*answer.cast::<Answer>() };
        // SAFETY: as in `routes_in`. An answer never has another script in it.
        let proxies = proxies.map(|proxies| unsafe { proxies.cast_unchecked::<CFDictionary<CFString, CFType>>() });
        let routes = proxies.map(|proxies| proxies.iter().filter_map(|proxy| route(&proxy)).collect());
        let reason = || error.map_or("unknown error".into(), CFError::to_string);
        answer.replace(Some(routes.ok_or_else(|| Error::Unavailable(reason()))));
    }

    let failed = |reason: &str| Error::Unavailable(reason.into());
    let answer = Answer::default();
    let info = ptr::addr_of!(answer).cast_mut().cast();
    let mut context = CFStreamClientContext { version: 0, info, retain: None, release: None, copyDescription: None };
    // SAFETY: the callback has the right type. The functions copy the context, and pass their result's ownership on.
    let source = unsafe {
        let source = match script {
            Script::Url(script) => CFNetworkExecuteProxyAutoConfigurationURL(script, url, on_answer, &mut context),
            Script::Text(script) => CFNetworkExecuteProxyAutoConfigurationScript(script, url, on_answer, &mut context),
        };
        CFRetained::from_raw(source.ok_or_else(|| failed("it could not be started"))?)
    };
    // The run loop has nothing else to do in a mode of our own, whatever this thread uses it for.
    let mode = CFString::from_static_str("rs.robius.proxy");
    let run_loop = CFRunLoop::current().ok_or_else(|| failed("this thread has no run loop"))?;
    run_loop.add_source(Some(&source), Some(&mode));
    let started_at = Instant::now();
    while answer.borrow().is_none() {
        let Some(time_left) = TIME_LIMIT.checked_sub(started_at.elapsed()) else {
            break;
        };
        CFRunLoop::run_in_mode(Some(&mode), time_left.as_secs_f64(), true);
    }
    // This also stops a download. From here on, nothing calls `on_answer` anymore.
    source.invalidate();
    answer.into_inner().unwrap_or_else(|| Err(failed("it took too long")))
}
