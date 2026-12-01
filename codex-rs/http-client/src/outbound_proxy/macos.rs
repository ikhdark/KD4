//! macOS system proxy resolution through SystemConfiguration and CFNetwork.

use std::ffi::c_void;
use std::ptr;
use std::time::Duration;
use std::time::Instant;

use super::RequestOrigin;
use super::OutboundProxyRoute;
use super::RouteFailureClass;
use super::SystemProxyDecision;
use super::validate_native_proxy_url;
use system_configuration::core_foundation::array::CFArray;
use system_configuration::core_foundation::array::CFArrayRef;
use system_configuration::core_foundation::base::CFEqual;
use system_configuration::core_foundation::base::CFGetTypeID;
use system_configuration::core_foundation::base::CFIndex;
use system_configuration::core_foundation::base::CFType;
use system_configuration::core_foundation::base::CFTypeRef;
use system_configuration::core_foundation::base::TCFType;
use system_configuration::core_foundation::base::kCFAllocatorDefault;
use system_configuration::core_foundation::dictionary::CFDictionary;
use system_configuration::core_foundation::dictionary::CFDictionaryRef;
use system_configuration::core_foundation::error::CFErrorRef;
use system_configuration::core_foundation::number::CFNumber;
use system_configuration::core_foundation::runloop::CFRunLoop;
use system_configuration::core_foundation::runloop::CFRunLoopSource;
use system_configuration::core_foundation::runloop::CFRunLoopSourceInvalidate;
use system_configuration::core_foundation::runloop::CFRunLoopSourceRef;
use system_configuration::core_foundation::runloop::kCFRunLoopDefaultMode;
use system_configuration::core_foundation::string::CFString;
use system_configuration::core_foundation::string::CFStringRef;
use system_configuration::core_foundation::url::CFURL;
use system_configuration::core_foundation::url::CFURLCreateWithString;
use system_configuration::core_foundation::url::CFURLGetTypeID;
use system_configuration::core_foundation::url::CFURLRef;
use system_configuration::dynamic_store::SCDynamicStoreBuilder;

const PAC_EXECUTION_TIMEOUT: Duration = Duration::from_secs(5);

type ProxyDictionary = CFDictionary<CFString, CFType>;
type ProxyArray = CFArray<ProxyDictionary>;

#[repr(C)]
struct CFStreamClientContext {
    version: CFIndex,
    info: *mut c_void,
    retain: Option<unsafe extern "C" fn(*mut c_void) -> *mut c_void>,
    release: Option<unsafe extern "C" fn(*mut c_void)>,
    copy_description: Option<unsafe extern "C" fn(*mut c_void) -> CFStringRef>,
}

type CFProxyAutoConfigurationResultCallback =
    unsafe extern "C" fn(*mut c_void, CFArrayRef, CFErrorRef);

#[link(name = "CFNetwork", kind = "framework")]
unsafe extern "C" {
    static kCFProxyTypeKey: CFStringRef;
    static kCFProxyHostNameKey: CFStringRef;
    static kCFProxyPortNumberKey: CFStringRef;
    static kCFProxyUsernameKey: CFStringRef;
    static kCFProxyPasswordKey: CFStringRef;
    static kCFProxyAutoConfigurationURLKey: CFStringRef;
    static kCFProxyAutoConfigurationJavaScriptKey: CFStringRef;
    static kCFProxyTypeNone: CFStringRef;
    static kCFProxyTypeHTTP: CFStringRef;
    static kCFProxyTypeHTTPS: CFStringRef;
    static kCFProxyTypeSOCKS: CFStringRef;
    static kCFProxyTypeAutoConfigurationURL: CFStringRef;
    static kCFProxyTypeAutoConfigurationJavaScript: CFStringRef;

    fn CFNetworkCopyProxiesForURL(url: CFURLRef, proxy_settings: CFDictionaryRef) -> CFArrayRef;
    fn CFNetworkExecuteProxyAutoConfigurationURL(
        proxy_auto_config_url: CFURLRef,
        target_url: CFURLRef,
        callback: CFProxyAutoConfigurationResultCallback,
        client_context: *mut CFStreamClientContext,
    ) -> CFRunLoopSourceRef;
    fn CFNetworkExecuteProxyAutoConfigurationScript(
        proxy_auto_config_script: CFStringRef,
        target_url: CFURLRef,
        callback: CFProxyAutoConfigurationResultCallback,
        client_context: *mut CFStreamClientContext,
    ) -> CFRunLoopSourceRef;
}

pub(super) fn resolve(
    request_url: &str,
    origin: &RequestOrigin,
    is_cancelled: &dyn Fn() -> bool,
) -> SystemProxyDecision {
    if is_cancelled() {
        return SystemProxyDecision::Unavailable { failure: RouteFailureClass::ConnectTimeout };
    }
    let Some(target_url) = cf_url(request_url) else {
        return SystemProxyDecision::Unavailable {
            failure: RouteFailureClass::InvalidProxyConfig,
        };
    };

    let Some(settings) = system_proxy_settings() else {
        return SystemProxyDecision::Unavailable {
            failure: RouteFailureClass::ProxyResolutionUnavailable,
        };
    };

    let Some(proxies) = copy_proxies_for_url(&target_url, &settings) else {
        return SystemProxyDecision::Unavailable {
            failure: RouteFailureClass::ProxyResolutionUnavailable,
        };
    };

    proxy_array_decision(&proxies, &target_url, origin, is_cancelled)
}

fn system_proxy_settings() -> Option<CFDictionary<CFString, CFType>> {
    let store = SCDynamicStoreBuilder::new("Codex").build()?;
    store.get_proxies()
}

fn copy_proxies_for_url(
    target_url: &CFURL,
    settings: &CFDictionary<CFString, CFType>,
) -> Option<ProxyArray> {
    let proxies = unsafe {
        CFNetworkCopyProxiesForURL(
            target_url.as_concrete_TypeRef(),
            settings.as_concrete_TypeRef(),
        )
    };
    if proxies.is_null() {
        None
    } else {
        Some(unsafe { ProxyArray::wrap_under_create_rule(proxies) })
    }
}

fn proxy_array_decision(
    proxies: &ProxyArray,
    target_url: &CFURL,
    origin: &RequestOrigin,
    is_cancelled: &dyn Fn() -> bool,
) -> SystemProxyDecision {
    proxy_entries_decision(
        proxies
            .into_iter()
            .take_while(|_| !is_cancelled())
            .map(|proxy| proxy_entry_decision(&proxy, target_url, origin, is_cancelled)),
    )
}

fn proxy_entries_decision(
    entries: impl IntoIterator<Item = ProxyEntryDecision>,
) -> SystemProxyDecision {
    let mut saw_unsupported = false;
    let mut failure = None;
    let mut routes = Vec::new();
    for entry in entries {
        match entry {
            ProxyEntryDecision::Direct => routes.push(OutboundProxyRoute::Direct),
            ProxyEntryDecision::Proxy { url } => routes.push(OutboundProxyRoute::Proxy { url, no_proxy: None }),
            ProxyEntryDecision::Fallback(candidates) => routes.extend(candidates),
            ProxyEntryDecision::UnsupportedScheme => saw_unsupported = true,
            ProxyEntryDecision::Unavailable(reason) => {
                if failure.is_none()
                    || failure == Some(RouteFailureClass::ProxyResolutionUnavailable)
                {
                    failure = Some(reason);
                }
            }
        }
    }

    if !routes.is_empty() {
        return match routes.as_slice() {
            [OutboundProxyRoute::Direct] => SystemProxyDecision::Direct,
            [OutboundProxyRoute::Proxy { url, .. }] => SystemProxyDecision::Proxy { url: url.clone() },
            _ => SystemProxyDecision::Fallback { routes },
        };
    }
    if saw_unsupported {
        SystemProxyDecision::Unavailable {
            failure: RouteFailureClass::UnsupportedProxyScheme,
        }
    } else if let Some(failure) = failure {
        SystemProxyDecision::Unavailable { failure }
    } else {
        SystemProxyDecision::Direct
    }
}

fn proxy_entry_decision(
    proxy: &ProxyDictionary,
    target_url: &CFURL,
    origin: &RequestOrigin,
    is_cancelled: &dyn Fn() -> bool,
) -> ProxyEntryDecision {
    let Some(proxy_type) = cf_string_value(proxy, unsafe { kCFProxyTypeKey }) else {
        return ProxyEntryDecision::Unavailable(RouteFailureClass::ProxyResolutionUnavailable);
    };

    if cf_string_equals(&proxy_type, unsafe { kCFProxyTypeNone }) {
        return ProxyEntryDecision::Direct;
    }

    if cf_string_equals(&proxy_type, unsafe { kCFProxyTypeHTTP }) {
        return concrete_proxy_entry(proxy, "http");
    }

    if cf_string_equals(&proxy_type, unsafe { kCFProxyTypeHTTPS }) {
        // CFNetwork's HTTPS proxy type is a tunneling proxy for HTTPS destinations; it does not
        // preserve an explicit TLS-to-proxy transport. See https://developer.apple.com/documentation/cfnetwork/kcfproxytypehttps.
        return concrete_proxy_entry(proxy, "http");
    }

    if cf_string_equals(&proxy_type, unsafe { kCFProxyTypeSOCKS }) {
        return ProxyEntryDecision::UnsupportedScheme;
    }

    if cf_string_equals(&proxy_type, unsafe { kCFProxyTypeAutoConfigurationURL }) {
        let Some(pac_url) = cf_url_value(proxy, unsafe { kCFProxyAutoConfigurationURLKey }) else {
            return ProxyEntryDecision::Unavailable(RouteFailureClass::ProxyResolutionUnavailable);
        };
        return pac_decision(
            execute_pac_url(&pac_url, target_url, is_cancelled),
            target_url,
            origin,
            is_cancelled,
        );
    }

    if cf_string_equals(&proxy_type, unsafe {
        kCFProxyTypeAutoConfigurationJavaScript
    }) {
        let Some(script) =
            cf_string_value(proxy, unsafe { kCFProxyAutoConfigurationJavaScriptKey })
        else {
            return ProxyEntryDecision::Unavailable(RouteFailureClass::ProxyResolutionUnavailable);
        };
        return pac_decision(
            execute_pac(is_cancelled, |callback, context| unsafe {
                CFNetworkExecuteProxyAutoConfigurationScript(
                    script.as_concrete_TypeRef(),
                    target_url.as_concrete_TypeRef(),
                    callback,
                    context,
                )
            }),
            target_url,
            origin,
            is_cancelled,
        );
    }

    ProxyEntryDecision::Unavailable(RouteFailureClass::ProxyResolutionUnavailable)
}

fn pac_decision(
    result: Result<ProxyArray, RouteFailureClass>,
    target_url: &CFURL,
    origin: &RequestOrigin,
    is_cancelled: &dyn Fn() -> bool,
) -> ProxyEntryDecision {
    let proxies = match result {
        Ok(proxies) => proxies,
        Err(RouteFailureClass::UnsupportedProxyScheme) => {
            return ProxyEntryDecision::UnsupportedScheme;
        }
        Err(failure) => return ProxyEntryDecision::Unavailable(failure),
    };

    match proxy_array_decision(&proxies, target_url, origin, is_cancelled) {
        SystemProxyDecision::Direct => ProxyEntryDecision::Direct,
        SystemProxyDecision::Proxy { url } => ProxyEntryDecision::Proxy { url },
        SystemProxyDecision::Fallback { routes } => ProxyEntryDecision::Fallback(routes),
        SystemProxyDecision::Unavailable {
            failure: RouteFailureClass::UnsupportedProxyScheme,
        } => ProxyEntryDecision::UnsupportedScheme,
        SystemProxyDecision::Unavailable { failure } => ProxyEntryDecision::Unavailable(failure),
    }
}

fn execute_pac_url(
    pac_url: &CFURL,
    target_url: &CFURL,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<ProxyArray, RouteFailureClass> {
    execute_pac(is_cancelled, |callback, context| unsafe {
        CFNetworkExecuteProxyAutoConfigurationURL(
            pac_url.as_concrete_TypeRef(),
            target_url.as_concrete_TypeRef(),
            callback,
            context,
        )
    })
}

fn execute_pac(
    is_cancelled: &dyn Fn() -> bool,
    create_source: impl FnOnce(
        CFProxyAutoConfigurationResultCallback,
        *mut CFStreamClientContext,
    ) -> CFRunLoopSourceRef,
) -> Result<ProxyArray, RouteFailureClass> {
    if is_cancelled() {
        return Err(RouteFailureClass::ConnectTimeout);
    }
    let mut state = PacRunLoopState { result: None };
    let mut context = CFStreamClientContext {
        version: 0,
        info: (&mut state as *mut PacRunLoopState).cast::<c_void>(),
        retain: None,
        release: None,
        copy_description: None,
    };

    let source = create_source(pac_result_callback, &mut context);
    if source.is_null() {
        return Err(RouteFailureClass::ProxyResolutionUnavailable);
    }

    let source = unsafe { CFRunLoopSource::wrap_under_create_rule(source) };
    let run_loop = CFRunLoop::get_current();
    let mode = unsafe { kCFRunLoopDefaultMode };
    run_loop.add_source(&source, mode);

    let started_at = Instant::now();
    while state.result.is_none() && !is_cancelled() {
        let remaining = PAC_EXECUTION_TIMEOUT.saturating_sub(started_at.elapsed());
        if remaining.is_zero() {
            break;
        }
        CFRunLoop::run_in_mode(mode, remaining.min(Duration::from_millis(25)), true);
    }

    if state.result.is_none() {
        unsafe { CFRunLoopSourceInvalidate(source.as_concrete_TypeRef()) };
    }
    run_loop.remove_source(&source, mode);
    state
        .result
        .unwrap_or(Err(RouteFailureClass::ConnectTimeout))
}

unsafe extern "C" fn pac_result_callback(
    client: *mut c_void,
    proxies: CFArrayRef,
    error: CFErrorRef,
) {
    let state = unsafe { &mut *client.cast::<PacRunLoopState>() };
    state.result = if !error.is_null() || proxies.is_null() {
        Some(Err(RouteFailureClass::ProxyResolutionUnavailable))
    } else {
        Some(Ok(unsafe { ProxyArray::wrap_under_get_rule(proxies) }))
    };
    CFRunLoop::get_current().stop();
}

struct PacRunLoopState {
    result: Option<Result<ProxyArray, RouteFailureClass>>,
}

fn concrete_proxy_entry(proxy: &ProxyDictionary, proxy_scheme: &str) -> ProxyEntryDecision {
    let Some(host) = cf_string_value(proxy, unsafe { kCFProxyHostNameKey })
        .map(|host| host.to_string())
        .filter(|host| !host.is_empty())
    else {
        return ProxyEntryDecision::Unavailable(RouteFailureClass::ProxyResolutionUnavailable);
    };

    let host = bracket_ipv6_host(&host);
    let authority = match cf_i32_value(proxy, unsafe { kCFProxyPortNumberKey }) {
        Some(port) if port > 0 => format!("{host}:{port}"),
        _ => host,
    };
    let username = cf_string_value(proxy, unsafe { kCFProxyUsernameKey });
    let password = cf_string_value(proxy, unsafe { kCFProxyPasswordKey });
    let userinfo = if username.is_some() || password.is_some() {
        format!(
            "{}:{}@",
            encode_proxy_credential(username.map(|value| value.to_string()).as_deref().unwrap_or("")),
            encode_proxy_credential(password.map(|value| value.to_string()).as_deref().unwrap_or("")),
        )
    } else {
        String::new()
    };
    let url = format!("{proxy_scheme}://{userinfo}{authority}");
    match validate_native_proxy_url(&url) {
        Ok(_) => ProxyEntryDecision::Proxy { url },
        Err(failure) => ProxyEntryDecision::Unavailable(failure),
    }
}

fn encode_proxy_credential(value: &str) -> String {
    // Encode raw CF strings, including '%' itself, so the consumer's single
    // userinfo decode reconstructs the original UTF-8 bytes and no delimiters.
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push('%');
            encoded.push(char::from(HEX[usize::from(byte >> 4)]));
            encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    encoded
}

fn bracket_ipv6_host(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

fn cf_string_value(proxy: &ProxyDictionary, key: CFStringRef) -> Option<CFString> {
    proxy
        .find(key)
        .and_then(|value| value.downcast::<CFString>())
}

fn cf_i32_value(proxy: &ProxyDictionary, key: CFStringRef) -> Option<i32> {
    proxy
        .find(key)
        .and_then(|value| value.downcast::<CFNumber>())
        .and_then(|value| value.to_i32())
}

fn cf_url_value(proxy: &ProxyDictionary, key: CFStringRef) -> Option<CFURL> {
    proxy.find(key).and_then(|value| {
        if unsafe { CFGetTypeID(value.as_CFTypeRef()) == CFURLGetTypeID() } {
            Some(unsafe { CFURL::wrap_under_get_rule(value.as_CFTypeRef() as CFURLRef) })
        } else {
            value
                .downcast::<CFString>()
                .and_then(|value| cf_url(value.to_string().as_str()))
        }
    })
}

fn cf_string_equals(value: &CFString, expected: CFStringRef) -> bool {
    unsafe { CFEqual(value.as_CFTypeRef(), expected as CFTypeRef) != 0 }
}

fn cf_url(value: &str) -> Option<CFURL> {
    let value = CFString::new(value);
    let url = unsafe {
        CFURLCreateWithString(
            kCFAllocatorDefault,
            value.as_concrete_TypeRef(),
            ptr::null(),
        )
    };
    if url.is_null() {
        None
    } else {
        Some(unsafe { CFURL::wrap_under_create_rule(url) })
    }
}

enum ProxyEntryDecision {
    Direct,
    Proxy { url: String },
    Fallback(Vec<OutboundProxyRoute>),
    UnsupportedScheme,
    Unavailable(RouteFailureClass),
}
