//! Windows system proxy resolution through WinHTTP.

use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::Duration;

use super::RequestOrigin;
use super::RouteFailureClass;
use super::SystemProxyDecision;
use super::native_proxy_decision;
use windows_sys::Win32::Foundation::ERROR_IO_PENDING;
use windows_sys::Win32::Foundation::ERROR_SUCCESS;
use windows_sys::Win32::Foundation::FALSE;
use windows_sys::Win32::Foundation::GetLastError;
use windows_sys::Win32::Foundation::GlobalFree;
use windows_sys::Win32::Foundation::TRUE;
use windows_sys::Win32::Networking::WinHttp::ERROR_WINHTTP_AUTODETECTION_FAILED;
use windows_sys::Win32::Networking::WinHttp::ERROR_WINHTTP_BAD_AUTO_PROXY_SCRIPT;
use windows_sys::Win32::Networking::WinHttp::ERROR_WINHTTP_INVALID_URL;
use windows_sys::Win32::Networking::WinHttp::ERROR_WINHTTP_LOGIN_FAILURE;
use windows_sys::Win32::Networking::WinHttp::ERROR_WINHTTP_OPERATION_CANCELLED;
use windows_sys::Win32::Networking::WinHttp::ERROR_WINHTTP_SCRIPT_EXECUTION_ERROR;
use windows_sys::Win32::Networking::WinHttp::ERROR_WINHTTP_SECURE_CERT_CN_INVALID;
use windows_sys::Win32::Networking::WinHttp::ERROR_WINHTTP_SECURE_CERT_DATE_INVALID;
use windows_sys::Win32::Networking::WinHttp::ERROR_WINHTTP_SECURE_CERT_REV_FAILED;
use windows_sys::Win32::Networking::WinHttp::ERROR_WINHTTP_SECURE_CERT_REVOKED;
use windows_sys::Win32::Networking::WinHttp::ERROR_WINHTTP_SECURE_CERT_WRONG_USAGE;
use windows_sys::Win32::Networking::WinHttp::ERROR_WINHTTP_SECURE_CHANNEL_ERROR;
use windows_sys::Win32::Networking::WinHttp::ERROR_WINHTTP_SECURE_FAILURE;
use windows_sys::Win32::Networking::WinHttp::ERROR_WINHTTP_SECURE_INVALID_CA;
use windows_sys::Win32::Networking::WinHttp::ERROR_WINHTTP_SECURE_INVALID_CERT;
use windows_sys::Win32::Networking::WinHttp::ERROR_WINHTTP_TIMEOUT;
use windows_sys::Win32::Networking::WinHttp::ERROR_WINHTTP_UNABLE_TO_DOWNLOAD_SCRIPT;
use windows_sys::Win32::Networking::WinHttp::ERROR_WINHTTP_UNHANDLED_SCRIPT_TYPE;
use windows_sys::Win32::Networking::WinHttp::ERROR_WINHTTP_UNRECOGNIZED_SCHEME;
use windows_sys::Win32::Networking::WinHttp::WINHTTP_ACCESS_TYPE_NO_PROXY;
use windows_sys::Win32::Networking::WinHttp::WINHTTP_ASYNC_RESULT;
use windows_sys::Win32::Networking::WinHttp::WINHTTP_AUTO_DETECT_TYPE_DHCP;
use windows_sys::Win32::Networking::WinHttp::WINHTTP_AUTO_DETECT_TYPE_DNS_A;
use windows_sys::Win32::Networking::WinHttp::WINHTTP_AUTOPROXY_AUTO_DETECT;
use windows_sys::Win32::Networking::WinHttp::WINHTTP_AUTOPROXY_CONFIG_URL;
use windows_sys::Win32::Networking::WinHttp::WINHTTP_AUTOPROXY_OPTIONS;
use windows_sys::Win32::Networking::WinHttp::WINHTTP_CALLBACK_FLAG_GETPROXYFORURL_COMPLETE;
use windows_sys::Win32::Networking::WinHttp::WINHTTP_CALLBACK_FLAG_REQUEST_ERROR;
use windows_sys::Win32::Networking::WinHttp::WINHTTP_CALLBACK_STATUS_GETPROXYFORURL_COMPLETE;
use windows_sys::Win32::Networking::WinHttp::WINHTTP_CALLBACK_STATUS_REQUEST_ERROR;
use windows_sys::Win32::Networking::WinHttp::WINHTTP_CURRENT_USER_IE_PROXY_CONFIG;
use windows_sys::Win32::Networking::WinHttp::WINHTTP_FLAG_ASYNC;
use windows_sys::Win32::Networking::WinHttp::WINHTTP_INTERNET_SCHEME_HTTP;
use windows_sys::Win32::Networking::WinHttp::WINHTTP_INTERNET_SCHEME_HTTPS;
use windows_sys::Win32::Networking::WinHttp::WINHTTP_PROXY_RESULT;
use windows_sys::Win32::Networking::WinHttp::WinHttpCloseHandle;
use windows_sys::Win32::Networking::WinHttp::WinHttpCreateProxyResolver;
use windows_sys::Win32::Networking::WinHttp::WinHttpFreeProxyResult;
use windows_sys::Win32::Networking::WinHttp::WinHttpGetIEProxyConfigForCurrentUser;
use windows_sys::Win32::Networking::WinHttp::WinHttpGetProxyForUrlEx;
use windows_sys::Win32::Networking::WinHttp::WinHttpGetProxyResult;
use windows_sys::Win32::Networking::WinHttp::WinHttpOpen;
use windows_sys::Win32::Networking::WinHttp::WinHttpSetStatusCallback;
use windows_sys::core::PWSTR;

static WINHTTP_SESSION: LazyLock<Mutex<Option<Arc<WinHttpHandle>>>> =
    LazyLock::new(|| Mutex::new(None));

type ProxyCompletion = Result<(), u32>;
static PROXY_COMPLETIONS: LazyLock<Mutex<HashMap<usize, mpsc::SyncSender<ProxyCompletion>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static NEXT_PROXY_CONTEXT: AtomicUsize = AtomicUsize::new(1);
const CANCELLATION_POLL_INTERVAL: Duration = Duration::from_millis(25);

pub(super) fn resolve(
    request_url: &str,
    origin: &RequestOrigin,
    is_cancelled: &dyn Fn() -> bool,
) -> SystemProxyDecision {
    if is_cancelled() {
        return cancelled_decision();
    }
    let ie_config = match current_user_ie_proxy_config() {
        Ok(config) => config,
        Err(failure) => {
            return SystemProxyDecision::Unavailable { failure };
        }
    };

    // Select exactly one configured source before resolution. Failure from that
    // source never activates a lower-priority configuration. As in Windows itself,
    // automatic detection that discovers no PAC file supplies no configuration.
    if let Some(pac_url) = ie_config.auto_config_url.as_deref() {
        return resolve_with_pac_url(request_url, pac_url, is_cancelled);
    }
    if ie_config.auto_detect
        && let Some(decision) = resolve_with_auto_detect(request_url, is_cancelled)
    {
        return decision;
    }
    if let Some(proxy) = ie_config.static_proxy.as_deref() {
        if ie_config.proxy_bypass.as_deref()
            .is_some_and(|bypass| proxy_bypass_matches_origin(bypass, origin))
        {
            return SystemProxyDecision::Direct;
        }
        return parse_static_proxy_list(proxy, &origin.scheme);
    }
    SystemProxyDecision::Direct
}

fn cancelled_decision() -> SystemProxyDecision {
    SystemProxyDecision::Unavailable { failure: RouteFailureClass::ConnectTimeout }
}

fn resolve_with_pac_url(
    request_url: &str,
    pac_url: &str,
    is_cancelled: &dyn Fn() -> bool,
) -> SystemProxyDecision {
    let pac_url = wide_null(pac_url);
    let options = WINHTTP_AUTOPROXY_OPTIONS {
        dwFlags: WINHTTP_AUTOPROXY_CONFIG_URL,
        dwAutoDetectFlags: 0,
        lpszAutoConfigUrl: pac_url.as_ptr(),
        lpvReserved: ptr::null_mut(),
        dwReserved: 0,
        fAutoLogonIfChallenged: TRUE,
    };
    resolve_with_winhttp_options(request_url, options, is_cancelled)
}

/// Returns `None` when WPAD discovers no PAC file on this network. A PAC file
/// that was discovered but cannot be downloaded or run remains unavailable.
fn resolve_with_auto_detect(
    request_url: &str,
    is_cancelled: &dyn Fn() -> bool,
) -> Option<SystemProxyDecision> {
    let options = WINHTTP_AUTOPROXY_OPTIONS {
        dwFlags: WINHTTP_AUTOPROXY_AUTO_DETECT,
        dwAutoDetectFlags: WINHTTP_AUTO_DETECT_TYPE_DHCP | WINHTTP_AUTO_DETECT_TYPE_DNS_A,
        lpszAutoConfigUrl: ptr::null(),
        lpvReserved: ptr::null_mut(),
        dwReserved: 0,
        fAutoLogonIfChallenged: FALSE,
    };
    let request_url = wide_null(request_url);
    // WPAD stays anonymous, so this is the one lookup the auto-logon path makes.
    match with_shared_winhttp_session(|session| {
        winhttp_proxy_result(session, &request_url, &options, is_cancelled)
    }) {
        Ok(result) => Some(result.decision()),
        Err(ERROR_WINHTTP_AUTODETECTION_FAILED) => None,
        Err(error) => Some(SystemProxyDecision::Unavailable { failure: classify_winhttp_error(error) }),
    }
}

fn resolve_with_winhttp_options(
    request_url: &str,
    mut options: WINHTTP_AUTOPROXY_OPTIONS,
    is_cancelled: &dyn Fn() -> bool,
) -> SystemProxyDecision {
    let request_url = wide_null(request_url);
    let result = with_shared_winhttp_session(|session| {
        resolve_with_auto_logon_fallback(options.fAutoLogonIfChallenged != FALSE, |auto_logon| {
            options.fAutoLogonIfChallenged = if auto_logon { TRUE } else { FALSE };
            winhttp_proxy_result(session, &request_url, &options, is_cancelled)
        })
    });
    match result {
        Ok(result) => result.decision(),
        Err(error) => SystemProxyDecision::Unavailable { failure: classify_winhttp_error(error) },
    }
}

fn winhttp_proxy_result(
    session: &WinHttpHandle,
    request_url: &[u16],
    options: &WINHTTP_AUTOPROXY_OPTIONS,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<ProxyResult, u32> {
    if is_cancelled() {
        return Err(ERROR_WINHTTP_OPERATION_CANCELLED);
    }
    let resolver = session.create_resolver()?;
    let (registration, receiver) = ProxyCallbackRegistration::new();
    if is_cancelled() {
        return Err(ERROR_WINHTTP_OPERATION_CANCELLED);
    }
    // SAFETY: the resolver and both terminated input strings remain valid for this
    // operation. The callback token indexes Rust-owned storage; it is not a pointer.
    let status = unsafe {
        WinHttpGetProxyForUrlEx(resolver.raw_handle(), request_url.as_ptr(), options, registration.0)
    };
    match status {
        ERROR_IO_PENDING => loop {
            if is_cancelled() {
                // Dropping this operation's resolver handle cancels it without
                // closing the shared WinHTTP session or affecting another URL.
                return Err(ERROR_WINHTTP_OPERATION_CANCELLED);
            }
            match receiver.recv_timeout(CANCELLATION_POLL_INTERVAL) {
                Ok(result) => {
                    result?;
                    break;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(ERROR_WINHTTP_OPERATION_CANCELLED),
            }
        },
        ERROR_SUCCESS => {}
        error => return Err(error),
    }
    if is_cancelled() {
        return Err(ERROR_WINHTTP_OPERATION_CANCELLED);
    }

    let mut raw = WINHTTP_PROXY_RESULT::default();
    // SAFETY: WinHTTP signalled completion and the resolver and result out-pointer are valid.
    let status = unsafe { WinHttpGetProxyResult(resolver.raw_handle(), &mut raw) };
    if status != ERROR_SUCCESS {
        return Err(status);
    }
    Ok(ProxyResult(raw))
}

struct ProxyCallbackRegistration(usize);

impl ProxyCallbackRegistration {
    fn new() -> (Self, mpsc::Receiver<ProxyCompletion>) {
        let (sender, receiver) = mpsc::sync_channel(1);
        let mut completions = PROXY_COMPLETIONS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // Zero is WinHTTP's no-context value. Never reuse a token, as WinHTTP
        // can deliver a final notification after close has returned.
        let id = NEXT_PROXY_CONTEXT
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .unwrap_or_else(|_| panic!("WinHTTP proxy callback tokens exhausted"));
        completions.insert(id, sender);
        (Self(id), receiver)
    }
}

impl Drop for ProxyCallbackRegistration {
    fn drop(&mut self) {
        PROXY_COMPLETIONS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&self.0);
    }
}

unsafe extern "system" fn proxy_status_callback(
    _handle: *mut c_void,
    context: usize,
    status: u32,
    info: *mut c_void,
    info_len: u32,
) {
    let result = match status {
        WINHTTP_CALLBACK_STATUS_GETPROXYFORURL_COMPLETE => Ok(()),
        WINHTTP_CALLBACK_STATUS_REQUEST_ERROR => {
            if info.is_null() || (info_len as usize) < std::mem::size_of::<WINHTTP_ASYNC_RESULT>() {
                return;
            }
            // SAFETY: WinHTTP supplies a WINHTTP_ASYNC_RESULT for REQUEST_ERROR
            // and keeps its buffer readable during this callback.
            Err(unsafe { info.cast::<WINHTTP_ASYNC_RESULT>().read_unaligned().dwError })
        }
        _ => return,
    };
    let completions = PROXY_COMPLETIONS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(sender) = completions.get(&context) {
        // A callback may race cancellation. No borrowed memory or resolver handle
        // is used after the callback returns, and a full channel must never block.
        let _ = sender.try_send(result);
    }
}

fn resolve_with_auto_logon_fallback<T>(
    allow_auto_logon: bool,
    mut resolve: impl FnMut(bool) -> Result<T, u32>,
) -> Result<T, u32> {
    // WinHTTP's out-of-process PAC cache is disabled when auto-logon is enabled.
    // Try anonymously first, then preserve the caller's authentication policy
    // only when the PAC server challenges. In particular, WPAD remains anonymous.
    match resolve(false) {
        Err(ERROR_WINHTTP_LOGIN_FAILURE) if allow_auto_logon => resolve(true),
        result => result,
    }
}

struct ProxyResult(WINHTTP_PROXY_RESULT);

impl ProxyResult {
    fn decision(&self) -> SystemProxyDecision {
        if self.0.cEntries == 0 || self.0.pEntries.is_null() {
            return SystemProxyDecision::Unavailable {
                failure: RouteFailureClass::ProxyResolutionUnavailable,
            };
        }
        // SAFETY: a successful WinHttpGetProxyResult owns at least the first
        // entry until WinHttpFreeProxyResult is called in Drop.
        let entry = unsafe { &*self.0.pEntries };
        // Only the first system result is authoritative, even if invalid or
        // unsupported. Later PAC entries are never connection alternatives.
        if entry.fProxy == FALSE {
            return SystemProxyDecision::Direct;
        }
        let scheme = match entry.ProxyScheme {
            WINHTTP_INTERNET_SCHEME_HTTP => "http",
            WINHTTP_INTERNET_SCHEME_HTTPS => "https",
            _ => return SystemProxyDecision::Unavailable {
                failure: RouteFailureClass::UnsupportedProxyScheme,
            },
        };
        if entry.pwszProxy.is_null() {
            return SystemProxyDecision::Unavailable { failure: RouteFailureClass::InvalidProxyConfig };
        }
        // SAFETY: the entry's terminated string belongs to the live result.
        let host = unsafe { wide_ptr_to_string(entry.pwszProxy) };
        let host = if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]")
        } else {
            host
        };
        let url = if entry.ProxyPort != 0 {
            format!("{scheme}://{host}:{}", entry.ProxyPort)
        } else {
            format!("{scheme}://{host}")
        };
        native_proxy_decision(url)
    }
}

impl Drop for ProxyResult {
    fn drop(&mut self) {
        // SAFETY: this owner exists only after a successful WinHttpGetProxyResult.
        unsafe { WinHttpFreeProxyResult(&mut self.0) };
    }
}

fn current_user_ie_proxy_config() -> Result<IeProxyConfig, RouteFailureClass> {
    let mut raw = WINHTTP_CURRENT_USER_IE_PROXY_CONFIG {
        fAutoDetect: FALSE,
        lpszAutoConfigUrl: ptr::null_mut(),
        lpszProxy: ptr::null_mut(),
        lpszProxyBypass: ptr::null_mut(),
    };
    // SAFETY: raw is an initialized writable output structure. On success its
    // returned strings are transferred to GlobalWideString for one-time freeing.
    let ok = unsafe { WinHttpGetIEProxyConfigForCurrentUser(&mut raw) };
    if ok == FALSE {
        return Err(classify_winhttp_error(last_error()));
    }

    let auto_config_url = GlobalWideString::from_raw(raw.lpszAutoConfigUrl).into_string();
    let static_proxy = GlobalWideString::from_raw(raw.lpszProxy).into_string();
    let proxy_bypass = GlobalWideString::from_raw(raw.lpszProxyBypass).into_string();

    Ok(IeProxyConfig {
        auto_detect: raw.fAutoDetect != FALSE,
        auto_config_url,
        static_proxy,
        proxy_bypass,
    })
}

struct IeProxyConfig {
    auto_detect: bool,
    auto_config_url: Option<String>,
    static_proxy: Option<String>,
    proxy_bypass: Option<String>,
}

struct GlobalWideString(PWSTR);

impl GlobalWideString {
    fn from_raw(ptr: PWSTR) -> Self {
        Self(ptr)
    }

    fn into_string(self) -> Option<String> {
        if self.0.is_null() {
            return None;
        }
        // SAFETY: private from_raw callers transfer WinHTTP-owned, terminated
        // UTF-16 strings; self retains the allocation until after this copy.
        let string = unsafe { wide_ptr_to_string(self.0) };
        if string.is_empty() {
            None
        } else {
            Some(string)
        }
    }
}

impl Drop for GlobalWideString {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: private constructors take ownership of WinHTTP output
            // strings allocated for GlobalFree; this owner frees each once.
            unsafe {
                GlobalFree(self.0.cast::<c_void>());
            }
        }
    }
}

struct WinHttpHandle(usize);

impl WinHttpHandle {
    fn open_session() -> Result<Self, u32> {
        let agent = wide_null("Codex");
        // SAFETY: agent is a live NUL-terminated UTF-16 buffer; null proxy
        // parameters are valid for WINHTTP_ACCESS_TYPE_NO_PROXY.
        let handle = unsafe {
            WinHttpOpen(
                agent.as_ptr(),
                WINHTTP_ACCESS_TYPE_NO_PROXY,
                ptr::null(),
                ptr::null(),
                WINHTTP_FLAG_ASYNC,
            )
        };
        if handle.is_null() {
            return Err(last_error());
        }
        let session = Self(handle as usize);
        // SAFETY: the newly opened session is live. Resolver handles inherit
        // the process-lifetime callback and each passes its own opaque ID.
        let previous = unsafe {
            WinHttpSetStatusCallback(
                session.raw_handle(),
                Some(proxy_status_callback),
                WINHTTP_CALLBACK_FLAG_REQUEST_ERROR | WINHTTP_CALLBACK_FLAG_GETPROXYFORURL_COMPLETE,
                0,
            )
        };
        // WINHTTP_INVALID_STATUS_CALLBACK is the SDK's (callback)-1 sentinel.
        if previous.is_some_and(|callback| callback as usize == usize::MAX) {
            return Err(last_error());
        }
        Ok(session)
    }

    fn create_resolver(&self) -> Result<Self, u32> {
        let mut resolver = ptr::null_mut();
        // SAFETY: self is a live WinHTTP session and resolver points to writable storage.
        let status = unsafe { WinHttpCreateProxyResolver(self.raw_handle(), &mut resolver) };
        if status != ERROR_SUCCESS {
            return Err(status);
        }
        Ok(Self(resolver as usize))
    }

    fn raw_handle(&self) -> *mut c_void {
        self.0 as *mut c_void
    }
}

impl Drop for WinHttpHandle {
    fn drop(&mut self) {
        let handle = self.raw_handle();
        if !handle.is_null() {
            // SAFETY: the owner closes each successful WinHTTP handle exactly once.
            unsafe { WinHttpCloseHandle(handle) };
        }
    }
}

fn with_shared_winhttp_session<T>(
    operation: impl FnOnce(&WinHttpHandle) -> Result<T, u32>,
) -> Result<T, u32> {
    let session = {
        let mut shared = WINHTTP_SESSION.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(session) = shared.as_ref() {
            Arc::clone(session)
        } else {
            let session = Arc::new(WinHttpHandle::open_session()?);
            *shared = Some(Arc::clone(&session));
            session
        }
    };
    operation(&session)
}

fn proxy_bypass_matches_origin(proxy_bypass: &str, origin: &RequestOrigin) -> bool {
    proxy_bypass
        .split(|ch: char| ch == ';' || ch == ',' || ch.is_whitespace())
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .any(|entry| {
            if entry.eq_ignore_ascii_case("<local>") {
                return !origin.host.trim_end_matches('.').contains(['.', ':']);
            }

            // ProxyOverride literals match a single host. Only an explicit
            // wildcard may match additional names; NO_PROXY suffix and CIDR
            // semantics do not apply to static Windows exceptions.
            let entry = entry
                .strip_prefix("http://")
                .or_else(|| entry.strip_prefix("https://"))
                .unwrap_or(entry);
            let (pattern, port) = if let Some(bracketed) = entry.strip_prefix('[') {
                let Some((host, suffix)) = bracketed.split_once(']') else {
                    return false;
                };
                if suffix.is_empty() {
                    (host, None)
                } else if let Some(port) =
                    suffix.strip_prefix(':').and_then(|p| p.parse::<u16>().ok())
                {
                    (host, Some(port))
                } else {
                    return false;
                }
            } else if let Some((host, port)) =
                entry.rsplit_once(':').filter(|(host, _)| !host.contains(':'))
            {
                let Ok(port) = port.parse::<u16>() else {
                    return false;
                };
                (host, Some(port))
            } else {
                (entry, None)
            };
            if port.is_some_and(|port| port != origin.port) {
                return false;
            }
            let host = origin.host.trim_end_matches('.');
            let pattern = pattern.trim_end_matches('.');
            if pattern.contains('*') {
                wildcard_host_match(&pattern.to_ascii_lowercase(), host)
            } else if let (Ok(expected), Ok(actual)) =
                (pattern.parse::<std::net::IpAddr>(), host.parse::<std::net::IpAddr>())
            {
                expected == actual
            } else {
                pattern.eq_ignore_ascii_case(host)
            }
        })
}

fn wildcard_host_match(pattern: &str, host: &str) -> bool {
    let mut remaining = host;
    let mut first = true;
    let mut parts = pattern.split('*').peekable();
    while let Some(part) = parts.next() {
        if part.is_empty() {
            continue;
        }
        if first && !pattern.starts_with('*') {
            let Some(stripped) = remaining.strip_prefix(part) else {
                return false;
            };
            remaining = stripped;
        } else if parts.peek().is_none() {
            return remaining.ends_with(part);
        } else {
            let Some(index) = remaining.find(part) else {
                return false;
            };
            remaining = &remaining[index + part.len()..];
        }
        first = false;
    }
    pattern.ends_with('*') || remaining.is_empty()
}

fn parse_static_proxy_list(input: &str, target_scheme: &str) -> SystemProxyDecision {
    // A scheme-specific mapping takes precedence over an unqualified entry.
    // A nonempty proxy setting that supplies no route for this scheme is inconclusive.
    let mut default = None;
    for token in input.split(|ch: char| ch == ';' || ch.is_whitespace())
        .filter(|token| !token.is_empty())
    {
        if let Some((scheme, authority)) = token.split_once('=') {
            if !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https" | "ftp" | "socks") {
                return SystemProxyDecision::Unavailable { failure: RouteFailureClass::InvalidProxyConfig };
            }
            if scheme.eq_ignore_ascii_case(target_scheme) {
                return static_proxy_decision(authority);
            }
        } else {
            default.get_or_insert(token);
        }
    }
    match default {
        Some(authority) => static_proxy_decision(authority),
        None => SystemProxyDecision::Unavailable { failure: RouteFailureClass::InvalidProxyConfig },
    }
}

fn static_proxy_decision(authority: &str) -> SystemProxyDecision {
    let url = if authority.contains("://") {
        authority.to_owned()
    } else {
        format!("http://{authority}")
    };
    native_proxy_decision(url)
}

fn wide_null(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe fn wide_ptr_to_string(ptr: PWSTR) -> String {
    let mut len = 0;
    // SAFETY: the caller guarantees a readable NUL-terminated UTF-16 allocation,
    // so every element through the first terminator belongs to that allocation.
    while unsafe { *ptr.add(len) } != 0 {
        len += 1;
    }
    // SAFETY: the scan above established len readable UTF-16 elements, and the
    // caller keeps the allocation alive for the duration of this copy.
    let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
    String::from_utf16_lossy(slice)
}

fn last_error() -> u32 {
    // SAFETY: GetLastError reads only the calling thread's last-error value and
    // has no pointer, handle, or initialization preconditions.
    unsafe { GetLastError() }
}

fn classify_winhttp_error(code: u32) -> RouteFailureClass {
    match code {
        ERROR_WINHTTP_TIMEOUT | ERROR_WINHTTP_OPERATION_CANCELLED => RouteFailureClass::ConnectTimeout,
        ERROR_WINHTTP_LOGIN_FAILURE => RouteFailureClass::ProxyAuthenticationRequired,
        ERROR_WINHTTP_AUTODETECTION_FAILED
        | ERROR_WINHTTP_BAD_AUTO_PROXY_SCRIPT
        | ERROR_WINHTTP_SCRIPT_EXECUTION_ERROR
        | ERROR_WINHTTP_UNABLE_TO_DOWNLOAD_SCRIPT
        | ERROR_WINHTTP_UNHANDLED_SCRIPT_TYPE => RouteFailureClass::ProxyResolutionUnavailable,
        ERROR_WINHTTP_SECURE_CERT_CN_INVALID
        | ERROR_WINHTTP_SECURE_CERT_DATE_INVALID
        | ERROR_WINHTTP_SECURE_CERT_REVOKED
        | ERROR_WINHTTP_SECURE_CERT_REV_FAILED
        | ERROR_WINHTTP_SECURE_CERT_WRONG_USAGE
        | ERROR_WINHTTP_SECURE_CHANNEL_ERROR
        | ERROR_WINHTTP_SECURE_FAILURE
        | ERROR_WINHTTP_SECURE_INVALID_CA
        | ERROR_WINHTTP_SECURE_INVALID_CERT => RouteFailureClass::TlsError,
        ERROR_WINHTTP_INVALID_URL | ERROR_WINHTTP_UNRECOGNIZED_SCHEME => {
            RouteFailureClass::InvalidProxyConfig
        }
        _ => RouteFailureClass::ResolverError,
    }
}
