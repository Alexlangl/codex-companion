use super::*;
use std::ffi::c_void;
use system_configuration::core_foundation::{
    array::CFArray,
    base::{CFType, TCFType},
    boolean::CFBoolean,
    number::CFNumber,
    string::{CFString, CFStringRef},
};
use system_configuration::dynamic_store::SCDynamicStoreBuilder;
use system_configuration::sys::schema_definitions::{
    kSCPropNetProxiesExceptionsList, kSCPropNetProxiesExcludeSimpleHostnames,
    kSCPropNetProxiesHTTPEnable, kSCPropNetProxiesHTTPPort, kSCPropNetProxiesHTTPProxy,
    kSCPropNetProxiesHTTPSEnable, kSCPropNetProxiesHTTPSPort, kSCPropNetProxiesHTTPSProxy,
};

pub(super) fn read_system_proxy() -> Option<ProxyConfig> {
    let store = SCDynamicStoreBuilder::new("codex-companion").build()?;
    let settings = store.get_proxies()?;
    let exceptions = string_array(&settings, unsafe { kSCPropNetProxiesExceptionsList });
    let exclude_simple_hostnames = exceptions.iter().any(|entry| entry.trim() == "<local>")
        || boolean_value(&settings, unsafe {
            kSCPropNetProxiesExcludeSimpleHostnames
        });
    Some(ProxyConfig {
        http: proxy_url(
            &settings,
            unsafe { kSCPropNetProxiesHTTPEnable },
            unsafe { kSCPropNetProxiesHTTPProxy },
            unsafe { kSCPropNetProxiesHTTPPort },
        ),
        https: proxy_url(
            &settings,
            unsafe { kSCPropNetProxiesHTTPSEnable },
            unsafe { kSCPropNetProxiesHTTPSProxy },
            unsafe { kSCPropNetProxiesHTTPSPort },
        ),
        pac: read_pac_url(&settings),
        all: proxy_url_named(
            &settings,
            "SOCKSEnable",
            "SOCKSProxy",
            "SOCKSPort",
            "socks5h",
        ),
        exceptions,
        exclude_simple_hostnames,
        ..Default::default()
    })
}

fn proxy_url(
    settings: &system_configuration::core_foundation::dictionary::CFDictionary<CFString, CFType>,
    enabled_key: CFStringRef,
    host_key: CFStringRef,
    port_key: CFStringRef,
) -> Option<String> {
    let enabled = settings
        .find(enabled_key)
        .and_then(|value| value.downcast::<CFNumber>())
        .and_then(|value| value.to_i32())
        == Some(1);
    if !enabled {
        return None;
    }
    let host = settings
        .find(host_key)
        .and_then(|value| value.downcast::<CFString>())?
        .to_string();
    if host.trim().is_empty() {
        return None;
    }
    let port = settings
        .find(port_key)
        .and_then(|value| value.downcast::<CFNumber>())
        .and_then(|value| value.to_i32());
    Some(match port {
        Some(port) => format!("http://{host}:{port}"),
        None => format!("http://{host}"),
    })
}

fn string_array(
    settings: &system_configuration::core_foundation::dictionary::CFDictionary<CFString, CFType>,
    key: CFStringRef,
) -> Vec<String> {
    let Some(array) = settings
        .find(key)
        .and_then(|value| value.downcast::<CFArray<*const c_void>>())
    else {
        return Vec::new();
    };
    array
        .iter()
        .filter_map(|value| {
            let value = unsafe { CFType::wrap_under_get_rule(*value) };
            value.downcast::<CFString>().map(|value| value.to_string())
        })
        .collect()
}

fn boolean_value(
    settings: &system_configuration::core_foundation::dictionary::CFDictionary<CFString, CFType>,
    key: CFStringRef,
) -> bool {
    settings.find(key).is_some_and(|value| {
        value
            .downcast::<CFBoolean>()
            .map(bool::from)
            .or_else(|| {
                value
                    .downcast::<CFNumber>()
                    .and_then(|value| value.to_i32())
                    .map(|value| value != 0)
            })
            .unwrap_or(false)
    })
}

fn proxy_url_named(
    settings: &system_configuration::core_foundation::dictionary::CFDictionary<CFString, CFType>,
    enabled: &str,
    host: &str,
    port: &str,
    scheme: &str,
) -> Option<String> {
    let key = CFString::new(enabled);
    if !boolean_value(settings, key.as_concrete_TypeRef()) {
        return None;
    }
    let host = settings
        .find(CFString::new(host))
        .and_then(|v| v.downcast::<CFString>())?
        .to_string();
    let port = settings
        .find(CFString::new(port))
        .and_then(|v| v.downcast::<CFNumber>())
        .and_then(|n| n.to_i32())?;
    let host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host
    };
    Some(format!("{scheme}://{host}:{port}"))
}
fn read_pac_url(
    settings: &system_configuration::core_foundation::dictionary::CFDictionary<CFString, CFType>,
) -> Option<String> {
    if !boolean_value(
        settings,
        CFString::new("ProxyAutoConfigEnable").as_concrete_TypeRef(),
    ) {
        return None;
    }
    Some(
        settings
            .find(CFString::new("ProxyAutoConfigURLString"))
            .and_then(|v| v.downcast::<CFString>())
            .map(|v| v.to_string())
            .unwrap_or_default(),
    )
}

#[link(name = "CFNetwork", kind = "framework")]
extern "C" {
    fn CFNetworkCopyProxiesForAutoConfigurationScript(
        script: CFStringRef,
        url: system_configuration::core_foundation::url::CFURLRef,
        error: *mut *const c_void,
    ) -> system_configuration::core_foundation::array::CFArrayRef;
    static kCFProxyTypeKey: CFStringRef;
    static kCFProxyHostNameKey: CFStringRef;
    static kCFProxyPortNumberKey: CFStringRef;
    static kCFProxyTypeNone: CFStringRef;
    static kCFProxyTypeHTTP: CFStringRef;
    static kCFProxyTypeHTTPS: CFStringRef;
    static kCFProxyTypeSOCKS: CFStringRef;
}

/// Native PAC interpreter provides the same DIRECT/domain rules as macOS.
/// Cache downloads and per-host decisions; credentials never enter PAC requests.
pub(super) fn resolve_pac(
    location: &str,
    destination: &url::Url,
) -> std::result::Result<Option<String>, ()> {
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};
    type Decisions =
        std::collections::BTreeMap<String, (Instant, std::result::Result<Option<String>, ()>)>;
    static DECISIONS: OnceLock<Mutex<Decisions>> = OnceLock::new();
    let mut destination = destination.clone();
    if destination.scheme() == "wss" {
        let _ = destination.set_scheme("https");
    }
    if destination.scheme() == "ws" {
        let _ = destination.set_scheme("http");
    }
    // PAC can branch on paths: cache the full URL, never only the hostname.
    let key = format!("{location}|{destination}");
    let decisions = DECISIONS.get_or_init(|| Mutex::new(Default::default()));
    if let Some((at, result)) = decisions.lock().map_err(|_| ())?.get(&key) {
        if at.elapsed() < Duration::from_secs(60) {
            return result.clone();
        }
    }
    let result = load_pac(location).and_then(|script| evaluate_pac(&script, &destination));
    let mut cache = decisions.lock().map_err(|_| ())?;
    if cache.len() >= 512 {
        cache.clear();
    }
    cache.insert(key, (Instant::now(), result.clone()));
    result
}
fn load_pac(location: &str) -> std::result::Result<String, ()> {
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};
    static CACHE: OnceLock<Mutex<Option<(String, Instant, std::result::Result<String, ()>)>>> =
        OnceLock::new();
    let mut cache = CACHE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .map_err(|_| ())?;
    if let Some((url, at, result)) = cache.as_ref() {
        if url == location && at.elapsed() < Duration::from_secs(60) {
            return result.clone();
        }
    }
    let result = (|| {
        let parsed = url::Url::parse(location).map_err(|_| ())?;
        if !matches!(parsed.scheme(), "https" | "http")
            || !parsed.username().is_empty()
            || parsed.password().is_some()
        {
            return Err(());
        }
        let output = std::process::Command::new("/usr/bin/curl")
            .args([
                "--silent",
                "--fail",
                "--noproxy",
                "*",
                "--max-time",
                "3",
                "--max-filesize",
                "1048576",
                "--proto",
                "=http,https",
                location,
            ])
            .output()
            .map_err(|_| ())?;
        if !output.status.success() || output.stdout.len() > 1024 * 1024 {
            return Err(());
        }
        String::from_utf8(output.stdout).map_err(|_| ())
    })();
    *cache = Some((location.into(), Instant::now(), result.clone()));
    result
}
fn evaluate_pac(script: &str, destination: &url::Url) -> std::result::Result<Option<String>, ()> {
    use system_configuration::core_foundation::{
        dictionary::CFDictionary,
        url::{CFURLCreateWithString, CFURL},
    };
    let script = CFString::new(script);
    let destination = CFString::new(destination.as_str());
    unsafe {
        let pointer = CFURLCreateWithString(
            std::ptr::null(),
            destination.as_concrete_TypeRef(),
            std::ptr::null(),
        );
        if pointer.is_null() {
            return Err(());
        }
        let url = CFURL::wrap_under_create_rule(pointer);
        let mut error = std::ptr::null();
        let pointer = CFNetworkCopyProxiesForAutoConfigurationScript(
            script.as_concrete_TypeRef(),
            url.as_concrete_TypeRef(),
            &mut error,
        );
        if !error.is_null() {
            let _ = CFType::wrap_under_create_rule(error);
        }
        if pointer.is_null() {
            return Err(());
        }
        let proxies: CFArray<*const c_void> = CFArray::wrap_under_create_rule(pointer);
        for proxy in proxies.iter() {
            let value = CFType::wrap_under_get_rule(*proxy);
            let Some(raw) = value.downcast::<CFDictionary>() else {
                continue;
            };
            let dict: CFDictionary<CFString, CFType> =
                CFDictionary::wrap_under_get_rule(raw.as_concrete_TypeRef());
            let kind = dict
                .find(kCFProxyTypeKey)
                .and_then(|v| v.downcast::<CFString>())
                .ok_or(())?;
            if kind == CFString::wrap_under_get_rule(kCFProxyTypeNone) {
                return Ok(None);
            }
            let scheme = if kind == CFString::wrap_under_get_rule(kCFProxyTypeHTTP) {
                "http"
            } else if kind == CFString::wrap_under_get_rule(kCFProxyTypeHTTPS) {
                "https"
            } else if kind == CFString::wrap_under_get_rule(kCFProxyTypeSOCKS) {
                "socks5h"
            } else {
                continue;
            };
            let host = dict
                .find(kCFProxyHostNameKey)
                .and_then(|v| v.downcast::<CFString>())
                .ok_or(())?
                .to_string();
            let port = dict
                .find(kCFProxyPortNumberKey)
                .and_then(|v| v.downcast::<CFNumber>())
                .and_then(|v| v.to_i32())
                .ok_or(())?;
            let host = if host.contains(':') {
                format!("[{host}]")
            } else {
                host
            };
            return Ok(Some(format!("{scheme}://{host}:{port}")));
        }
    }
    Err(())
}
#[cfg(test)]
mod pac_tests {
    use super::*;
    #[test]
    fn native_pac_honors_direct_and_socks_routes() {
        let script="function FindProxyForURL(url, host) { if (host === 'internal.test') return 'DIRECT'; return 'SOCKS 127.0.0.1:1080'; }";
        assert_eq!(
            evaluate_pac(script, &url::Url::parse("https://internal.test/x").unwrap()),
            Ok(None)
        );
        assert_eq!(
            evaluate_pac(script, &url::Url::parse("https://outside.test/x").unwrap()),
            Ok(Some("socks5h://127.0.0.1:1080".into()))
        );
    }
}
