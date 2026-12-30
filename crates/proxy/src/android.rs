//! Android gives each app the proxy of its current network, and Java's `ProxySelector` applies
//! it to a URL, along with its exceptions. A network's script runs in a process of the system's.

use jni::{
    objects::{JObject, JString, JValue},
    JNIEnv,
};

use crate::{target::Target, within_time_limit, Error, Proxy, ProxyKind, Result, Route};

pub(crate) fn routes(target: &Target) -> Result<Vec<Route>> {
    let url = target.url();
    let ask = move |env: &mut JNIEnv<'_>, _: &JObject<'_>| {
        let routes = env.with_local_frame(16, |env| select(env, &url));
        if routes.is_err() {
            // The app would crash if this thread ended with a pending exception.
            let _ = env.exception_clear();
        }
        routes
    };
    let failed = |error| Error::Unavailable(format!("a JNI call failed: {error}"));
    within_time_limit(move || robius_android_env::with_application_context(ask).and_then(|routes| routes).map_err(failed))
}

fn select(env: &mut JNIEnv<'_>, url: &str) -> jni::errors::Result<Vec<Route>> {
    let selector = env.call_static_method("java/net/ProxySelector", "getDefault", "()Ljava/net/ProxySelector;", &[])?.l()?;
    if selector.is_null() {
        return Ok(Vec::new());
    }
    let url = env.new_string(url)?;
    let uri = env.call_static_method("java/net/URI", "create", "(Ljava/lang/String;)Ljava/net/URI;", &[JValue::Object(&url)])?.l()?;
    let proxies = env.call_method(selector, "select", "(Ljava/net/URI;)Ljava/util/List;", &[JValue::Object(&uri)])?.l()?;
    let count = env.call_method(&proxies, "size", "()I", &[])?.i()?;
    let mut routes = Vec::new();
    for index in 0..count {
        let route = env.with_local_frame(16, |env| {
            let proxy = env.call_method(&proxies, "get", "(I)Ljava/lang/Object;", &[JValue::Int(index)])?.l()?;
            route(env, &proxy)
        })?;
        routes.push(route);
    }
    Ok(routes)
}

/// Reads a `java.net.Proxy`.
fn route(env: &mut JNIEnv<'_>, proxy: &JObject<'_>) -> jni::errors::Result<Route> {
    let kind = env.call_method(proxy, "type", "()Ljava/net/Proxy$Type;", &[])?.l()?;
    let kind = JString::from(env.call_method(kind, "name", "()Ljava/lang/String;", &[])?.l()?);
    let kind = match String::from(env.get_string(&kind)?).as_str() {
        "HTTP" => ProxyKind::Http,
        "SOCKS" => ProxyKind::Socks5,
        _ => return Ok(None),
    };
    let address = env.call_method(proxy, "address", "()Ljava/net/SocketAddress;", &[])?.l()?;
    // Unlike `getHostName`, this never looks up the name of an address.
    let host = JString::from(env.call_method(&address, "getHostString", "()Ljava/lang/String;", &[])?.l()?);
    let host = String::from(env.get_string(&host)?);
    let port = env.call_method(&address, "getPort", "()I", &[])?.i()? as u16;
    Ok(Some(Proxy { kind, host, port, credentials: None }))
}
