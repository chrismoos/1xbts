use std::ffi::{CStr, CString};
use std::fmt;
use std::net::SocketAddr;
use std::os::raw::{c_char, c_int, c_void};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::error::{Error, Result, native_status};
use crate::runtime::ThreadGuard;

const EINVAL: c_int = libc::EINVAL;
const ENOMEM: c_int = libc::ENOMEM;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Transport {
    Udp,
    Tcp,
    Tls,
}

impl Transport {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Udp => "udp",
            Self::Tcp => "tcp",
            Self::Tls => "tls",
        }
    }

    fn to_raw(self) -> libre_sys::sip_transp {
        match self {
            Self::Udp => libre_sys::sip_transp::SIP_TRANSP_UDP,
            Self::Tcp => libre_sys::sip_transp::SIP_TRANSP_TCP,
            Self::Tls => libre_sys::sip_transp::SIP_TRANSP_TLS,
        }
    }

    fn from_raw(raw: libre_sys::sip_transp) -> Option<Self> {
        match raw {
            libre_sys::sip_transp::SIP_TRANSP_UDP => Some(Self::Udp),
            libre_sys::sip_transp::SIP_TRANSP_TCP => Some(Self::Tcp),
            libre_sys::sip_transp::SIP_TRANSP_TLS => Some(Self::Tls),
            _ => None,
        }
    }
}

impl TryFrom<&str> for Transport {
    type Error = String;

    fn try_from(value: &str) -> std::result::Result<Self, Self::Error> {
        match value.trim().to_ascii_lowercase().as_str() {
            "udp" => Ok(Self::Udp),
            "tcp" => Ok(Self::Tcp),
            "tls" => Ok(Self::Tls),
            other => Err(format!("unsupported SIP transport {other:?}")),
        }
    }
}

pub struct SocketAddress {
    raw: libre_sys::sa,
}

impl SocketAddress {
    pub fn from_socket_addr(addr: SocketAddr) -> Result<Self> {
        if !libre_sys::LIBRE_AVAILABLE {
            return Err(Error::NativeUnavailable);
        }

        let ip = CString::new(addr.ip().to_string())?;
        // SAFETY: sa is a plain C value initialized by sa_set_str below.
        let mut raw = unsafe { std::mem::zeroed::<libre_sys::sa>() };

        // SAFETY: raw is valid for writes and ip is a NUL-terminated C string.
        let status = unsafe { libre_sys::sa_set_str(&mut raw, ip.as_ptr(), addr.port()) };
        native_status("sa_set_str", status)?;

        Ok(Self { raw })
    }

    pub(crate) fn as_ptr(&self) -> *const libre_sys::sa {
        &self.raw
    }
}

pub struct SipStack {
    ptr: NonNull<libre_sys::sip>,
    options_listener: Option<NonNull<libre_sys::sip_lsnr>>,
    _trace_ctx: Option<Box<libre_sys::cdma_libre_sip_ctx>>,
    _trace_state: Option<Box<SipTraceState>>,
}

// SAFETY: SipStack serializes all libre API access through ThreadGuard,
// ensuring only one thread calls into the libre C library at a time. The
// raw pointer is reference-counted on the C side and only freed via Drop.
unsafe impl Send for SipStack {}
unsafe impl Sync for SipStack {}

impl fmt::Debug for SipStack {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SipStack")
            .field("ptr", &self.ptr)
            .finish_non_exhaustive()
    }
}

impl SipStack {
    pub fn new(user_agent: &str) -> Result<Self> {
        Self::new_with_trace(user_agent, None)
    }

    pub fn new_with_trace(
        user_agent: &str,
        trace_handler: Option<Arc<dyn SipTraceHandler>>,
    ) -> Result<Self> {
        if !libre_sys::LIBRE_AVAILABLE {
            return Err(Error::NativeUnavailable);
        }

        let user_agent = CString::new(user_agent)?;
        let mut sip = std::ptr::null_mut();
        let mut trace_state = trace_handler.map(|handler| Box::new(SipTraceState { handler }));
        let mut trace_ctx = trace_state.as_mut().map(|state| {
            Box::new(libre_sys::cdma_libre_sip_ctx {
                trace: Some(sip_trace_handler),
                arg: state.as_mut() as *mut SipTraceState as *mut c_void,
            })
        });
        let trace_ctx_ptr = trace_ctx.as_mut().map_or(std::ptr::null_mut(), |ctx| {
            ctx.as_mut() as *mut libre_sys::cdma_libre_sip_ctx
        });

        // SAFETY: sip is an out pointer and user_agent is a valid C string.
        let status = unsafe {
            libre_sys::cdma_libre_sip_alloc(&mut sip, user_agent.as_ptr(), trace_ctx_ptr)
        };
        native_status("cdma_libre_sip_alloc", status)?;

        let ptr = NonNull::new(sip).ok_or(Error::Native {
            operation: "cdma_libre_sip_alloc",
            status: -1,
        })?;

        let mut stack = Self {
            ptr,
            options_listener: None,
            _trace_ctx: trace_ctx,
            _trace_state: trace_state,
        };
        let mut listener = std::ptr::null_mut();
        // SAFETY: stack retains the SIP object until after the listener is destroyed.
        let status =
            unsafe { libre_sys::cdma_libre_sip_options_listen(&mut listener, stack.ptr.as_ptr()) };
        native_status("cdma_libre_sip_options_listen", status)?;
        stack.options_listener = Some(NonNull::new(listener).ok_or(Error::Native {
            operation: "cdma_libre_sip_options_listen",
            status: -1,
        })?);
        Ok(stack)
    }

    pub fn add_transport(&self, transport: Transport, listen_addr: &SocketAddress) -> Result<()> {
        let _guard = ThreadGuard::enter();
        // SAFETY: self.ptr and listen_addr are valid libre objects.
        let status = unsafe {
            libre_sys::cdma_libre_sip_transp_add(
                self.ptr.as_ptr(),
                transport.to_raw(),
                listen_addr.as_ptr(),
            )
        };
        native_status("cdma_libre_sip_transp_add", status)
    }

    fn as_ptr(&self) -> *mut libre_sys::sip {
        self.ptr.as_ptr()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SipTraceEvent {
    pub tx: bool,
    pub transport: Transport,
    pub src: Option<String>,
    pub dst: Option<String>,
    pub packet: Vec<u8>,
}

pub trait SipTraceHandler: Send + Sync + 'static {
    fn on_trace(&self, event: SipTraceEvent);
}

struct SipTraceState {
    handler: Arc<dyn SipTraceHandler>,
}

unsafe extern "C" fn sip_trace_handler(
    arg: *mut c_void,
    tx: u8,
    tp: libre_sys::sip_transp,
    src: *const libre_sys::sa,
    dst: *const libre_sys::sa,
    pkt: *const u8,
    len: usize,
) {
    if arg.is_null() || pkt.is_null() {
        return;
    }

    let Some(transport) = Transport::from_raw(tp) else {
        return;
    };

    // SAFETY: arg is the SipTraceState retained by SipStack.
    let state = unsafe { &*(arg as *const SipTraceState) };
    // SAFETY: libre guarantees pkt points to len bytes for this callback.
    let packet = unsafe { std::slice::from_raw_parts(pkt, len).to_vec() };

    state.handler.on_trace(SipTraceEvent {
        tx: tx != 0,
        transport,
        src: format_sa(src),
        dst: format_sa(dst),
        packet,
    });
}

fn format_sa(addr: *const libre_sys::sa) -> Option<String> {
    if addr.is_null() {
        return None;
    }

    let mut host = [0 as c_char; 128];
    // SAFETY: addr is provided by libre and host is a writable buffer.
    let status = unsafe { libre_sys::sa_ntop(addr, host.as_mut_ptr(), host.len() as c_int) };
    if status != 0 {
        return None;
    }

    // SAFETY: sa_ntop writes a NUL-terminated string on success.
    let host = unsafe { CStr::from_ptr(host.as_ptr()) }
        .to_string_lossy()
        .into_owned();
    // SAFETY: addr is provided by libre for this callback.
    let port = unsafe { libre_sys::sa_port(addr) };

    if host.contains(':') {
        Some(format!("[{host}]:{port}"))
    } else {
        Some(format!("{host}:{port}"))
    }
}

impl Drop for SipStack {
    fn drop(&mut self) {
        let _guard = ThreadGuard::enter();
        if let Some(listener) = self.options_listener.take() {
            // SAFETY: the listener is owned by this stack and its SIP object is still alive.
            unsafe { libre_sys::cdma_libre_sip_options_deref(listener.as_ptr()) };
        }
        // SAFETY: ptr is owned by this wrapper and can be force-closed on drop.
        unsafe {
            libre_sys::cdma_libre_sip_close(self.ptr.as_ptr(), 1);
            libre_sys::cdma_libre_sip_deref(self.ptr.as_ptr());
        }
    }
}

#[derive(Debug)]
pub struct SipSessionSocket {
    ptr: NonNull<libre_sys::sipsess_sock>,
}

// SAFETY: SipSessionSocket is only accessed through ThreadGuard and is dropped
// before the SIP stack/event loop are torn down by the gateway backend.
unsafe impl Send for SipSessionSocket {}
unsafe impl Sync for SipSessionSocket {}

impl SipSessionSocket {
    pub fn listen(stack: &SipStack) -> Result<Self> {
        if !libre_sys::LIBRE_AVAILABLE {
            return Err(Error::NativeUnavailable);
        }

        let _guard = ThreadGuard::enter();
        let mut sock = std::ptr::null_mut();

        // SAFETY: sock is an out pointer and stack is a valid SIP stack.
        let status = unsafe { libre_sys::cdma_libre_sipsess_listen(&mut sock, stack.as_ptr()) };
        native_status("cdma_libre_sipsess_listen", status)?;

        let ptr = NonNull::new(sock).ok_or(Error::Native {
            operation: "cdma_libre_sipsess_listen",
            status: -1,
        })?;

        Ok(Self { ptr })
    }

    fn as_ptr(&self) -> *mut libre_sys::sipsess_sock {
        self.ptr.as_ptr()
    }
}

impl Drop for SipSessionSocket {
    fn drop(&mut self) {
        let _guard = ThreadGuard::enter();
        // SAFETY: ptr is owned by this wrapper.
        unsafe {
            libre_sys::cdma_libre_sipsess_close_all(self.ptr.as_ptr());
            libre_sys::cdma_libre_sipsess_sock_deref(self.ptr.as_ptr());
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OutboundSipSessionConfig {
    pub session_id: String,
    pub to_uri: String,
    pub from_name: Option<String>,
    pub from_uri: String,
    pub contact_user: String,
    pub call_id: Option<String>,
    pub sdp_offer: String,
    pub auth: Option<SipCredentials>,
    /// Header lines added to the INVITE, each ending in CRLF.
    pub extra_headers: Option<String>,
}

#[derive(Clone, Eq, PartialEq)]
pub struct SipCredentials {
    pub username: String,
    pub password: String,
}

impl fmt::Debug for SipCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SipCredentials")
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .finish()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SipRegistrationConfig {
    pub registrar_uri: String,
    pub to_uri: String,
    pub from_name: Option<String>,
    pub from_uri: String,
    pub contact_user: String,
    pub expires_secs: u32,
    pub keepalive_interval_secs: u32,
    pub auth: Option<SipCredentials>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SipRegistrationEvent {
    Response {
        error: i32,
        sip_status: u16,
        reason: Option<String>,
    },
}

pub trait SipRegistrationHandler: Send + Sync + 'static {
    fn on_event(&self, event: SipRegistrationEvent);

    fn on_auth_challenge(&self, _realm: Option<&str>) {}
}

struct SipRegistrationState {
    auth: Option<SipCredentials>,
    handler: Arc<dyn SipRegistrationHandler>,
}

#[derive(Debug)]
struct SipRegistrationStrings {
    registrar_uri: CString,
    to_uri: CString,
    from_name: Option<CString>,
    from_uri: CString,
    contact_user: CString,
}

impl SipRegistrationStrings {
    fn new(config: &SipRegistrationConfig) -> Result<Self> {
        Ok(Self {
            registrar_uri: CString::new(config.registrar_uri.clone())?,
            to_uri: CString::new(config.to_uri.clone())?,
            from_name: config
                .from_name
                .as_ref()
                .map(|value| CString::new(value.as_str()))
                .transpose()?,
            from_uri: CString::new(config.from_uri.clone())?,
            contact_user: CString::new(config.contact_user.clone())?,
        })
    }
}

pub struct SipRegistration {
    ptr: NonNull<libre_sys::sipreg>,
    _ctx: Box<libre_sys::cdma_libre_sipreg_ctx>,
    _state: Box<SipRegistrationState>,
    _strings: SipRegistrationStrings,
}

// SAFETY: SipRegistration is owned by the gateway backend. All C operations go
// through ThreadGuard. Callback state is retained for the lifetime of the
// native registration object.
unsafe impl Send for SipRegistration {}
unsafe impl Sync for SipRegistration {}

impl SipRegistration {
    pub fn register(
        stack: &SipStack,
        config: SipRegistrationConfig,
        handler: Arc<dyn SipRegistrationHandler>,
    ) -> Result<Self> {
        if !libre_sys::LIBRE_AVAILABLE {
            return Err(Error::NativeUnavailable);
        }

        let strings = SipRegistrationStrings::new(&config)?;
        let mut state = Box::new(SipRegistrationState {
            auth: config.auth,
            handler,
        });
        let mut ctx = Box::new(libre_sys::cdma_libre_sipreg_ctx {
            handlers: &SIP_REGISTRATION_HANDLERS,
            arg: state.as_mut() as *mut SipRegistrationState as *mut c_void,
            sip: std::ptr::null_mut(),
            keepalive: std::ptr::null_mut(),
            keepalive_interval_secs: config.keepalive_interval_secs,
        });
        let registration = libre_sys::cdma_libre_registration {
            registrar_uri: strings.registrar_uri.as_ptr(),
            to_uri: strings.to_uri.as_ptr(),
            from_name: strings
                .from_name
                .as_ref()
                .map_or(std::ptr::null(), |value| value.as_ptr()),
            from_uri: strings.from_uri.as_ptr(),
            contact_user: strings.contact_user.as_ptr(),
            expires: config.expires_secs,
            keepalive_interval_secs: config.keepalive_interval_secs,
            auth_enabled: u8::from(state.auth.is_some()),
            ctx: ctx.as_mut() as *mut libre_sys::cdma_libre_sipreg_ctx,
        };

        let _guard = ThreadGuard::enter();
        let mut reg = std::ptr::null_mut();

        // SAFETY: registration points to valid C strings and callback context
        // retained by the returned SipRegistration.
        let status =
            unsafe { libre_sys::cdma_libre_sipreg_alloc(&mut reg, stack.as_ptr(), &registration) };
        native_status("cdma_libre_sipreg_alloc", status)?;

        let ptr = NonNull::new(reg).ok_or(Error::Native {
            operation: "cdma_libre_sipreg_alloc",
            status: -1,
        })?;

        // SAFETY: ptr is a valid sipreg returned by libre.
        let status = unsafe { libre_sys::cdma_libre_sipreg_send(ptr.as_ptr()) };
        if status != 0 {
            // SAFETY: ptr is owned here because construction has not succeeded.
            unsafe { libre_sys::cdma_libre_sipreg_deref(ptr.as_ptr()) };
        }
        native_status("cdma_libre_sipreg_send", status)?;

        Ok(Self {
            ptr,
            _ctx: ctx,
            _state: state,
            _strings: strings,
        })
    }
}

impl Drop for SipRegistration {
    fn drop(&mut self) {
        let _guard = ThreadGuard::enter();
        // SAFETY: ptr is owned by this wrapper. libre's sipreg destructor sends
        // an unregister request when the registration is active.
        unsafe { libre_sys::cdma_libre_sipreg_keepalive_stop(self._ctx.as_mut()) };
        unsafe { libre_sys::cdma_libre_sipreg_deref(self.ptr.as_ptr()) };
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum OutboundSipSessionEvent {
    Progress {
        session_id: String,
        sip_status: u16,
        sdp: Vec<u8>,
    },
    Answer {
        session_id: String,
        sip_status: u16,
        sdp: Vec<u8>,
    },
    Established {
        session_id: String,
        sip_status: u16,
    },
    Closed {
        session_id: String,
        error: i32,
        sip_status: u16,
    },
}

pub trait OutboundSipSessionHandler: Send + Sync + 'static {
    fn on_event(&self, event: OutboundSipSessionEvent);

    fn on_auth_challenge(&self, _realm: Option<&str>) {}

    /// A re-INVITE offer from the peer. Returns the SDP answer, or `None` to
    /// answer with the current local SDP.
    fn on_remote_offer(&self, _sdp: &[u8]) -> Option<String> {
        None
    }
}

struct OutboundSipSessionState {
    session_id: String,
    /// The current local SDP, sent in the INVITE and in answers to re-INVITEs.
    sdp: Mutex<CString>,
    answered: AtomicBool,
    auth: Option<SipCredentials>,
    handler: Arc<dyn OutboundSipSessionHandler>,
}

#[derive(Debug)]
struct OutboundSipSessionStrings {
    to_uri: CString,
    from_name: Option<CString>,
    from_uri: CString,
    contact_user: CString,
    call_id: Option<CString>,
    extra_headers: Option<CString>,
}

impl OutboundSipSessionStrings {
    fn new(config: &OutboundSipSessionConfig) -> Result<Self> {
        Ok(Self {
            to_uri: CString::new(config.to_uri.clone())?,
            from_name: config
                .from_name
                .as_ref()
                .map(|value| CString::new(value.as_str()))
                .transpose()?,
            from_uri: CString::new(config.from_uri.clone())?,
            contact_user: CString::new(config.contact_user.clone())?,
            call_id: config
                .call_id
                .as_ref()
                .map(|value| CString::new(value.as_str()))
                .transpose()?,
            extra_headers: config
                .extra_headers
                .as_ref()
                .filter(|value| !value.is_empty())
                .map(|value| CString::new(value.as_str()))
                .transpose()?,
        })
    }
}

pub struct OutboundSipSession {
    ptr: std::sync::atomic::AtomicPtr<libre_sys::sipsess>,
    _ctx: Box<libre_sys::cdma_libre_sipsess_ctx>,
    _state: Box<OutboundSipSessionState>,
    _strings: OutboundSipSessionStrings,
}

// SAFETY: OutboundSipSession is stored behind a Mutex in the gateway backend.
// All C operations go through ThreadGuard and callbacks only use the retained
// state pointer, which lives as long as the session.
unsafe impl Send for OutboundSipSession {}
unsafe impl Sync for OutboundSipSession {}

impl OutboundSipSession {
    pub fn connect(
        socket: &SipSessionSocket,
        config: OutboundSipSessionConfig,
        handler: Arc<dyn OutboundSipSessionHandler>,
    ) -> Result<Self> {
        if !libre_sys::LIBRE_AVAILABLE {
            return Err(Error::NativeUnavailable);
        }

        let strings = OutboundSipSessionStrings::new(&config)?;
        let mut state = Box::new(OutboundSipSessionState {
            session_id: config.session_id,
            sdp: Mutex::new(CString::new(config.sdp_offer)?),
            answered: AtomicBool::new(false),
            auth: config.auth,
            handler,
        });
        let mut ctx = Box::new(libre_sys::cdma_libre_sipsess_ctx {
            handlers: &OUTBOUND_SESSION_HANDLERS,
            arg: state.as_mut() as *mut OutboundSipSessionState as *mut c_void,
        });

        let call = libre_sys::cdma_libre_outbound_call {
            to_uri: strings.to_uri.as_ptr(),
            from_name: strings
                .from_name
                .as_ref()
                .map_or(std::ptr::null(), |value| value.as_ptr()),
            from_uri: strings.from_uri.as_ptr(),
            contact_user: strings.contact_user.as_ptr(),
            call_id: strings
                .call_id
                .as_ref()
                .map_or(std::ptr::null(), |value| value.as_ptr()),
            auth_enabled: u8::from(state.auth.is_some()),
            ctx: ctx.as_mut() as *mut libre_sys::cdma_libre_sipsess_ctx,
            extra_headers: strings
                .extra_headers
                .as_ref()
                .map_or(std::ptr::null(), |value| value.as_ptr()),
        };

        let _guard = ThreadGuard::enter();
        let mut sess = std::ptr::null_mut();

        // SAFETY: call points to valid C strings and callback context that are
        // retained by the returned OutboundSipSession.
        let status =
            unsafe { libre_sys::cdma_libre_sipsess_connect(&mut sess, socket.as_ptr(), &call) };
        native_status("cdma_libre_sipsess_connect", status)?;

        let ptr = NonNull::new(sess).ok_or(Error::Native {
            operation: "cdma_libre_sipsess_connect",
            status: -1,
        })?;

        Ok(Self {
            ptr: std::sync::atomic::AtomicPtr::new(ptr.as_ptr()),
            _ctx: ctx,
            _state: state,
            _strings: strings,
        })
    }

    /// Sends a re-INVITE with `sdp` as the new offer. Later re-INVITEs from
    /// the peer are answered with it too.
    pub fn modify(&self, sdp: &str) -> Result<()> {
        let sdp = CString::new(sdp)?;
        *self._state.sdp.lock().unwrap_or_else(|e| e.into_inner()) = sdp.clone();
        let ptr = self.ptr.load(std::sync::atomic::Ordering::Acquire);
        modify_session(ptr, &sdp)
    }

    pub fn abort(&self) {
        // The owned reference must be released once. libre retains its own references for BYE/CANCEL.
        let ptr = self
            .ptr
            .swap(std::ptr::null_mut(), std::sync::atomic::Ordering::AcqRel);
        if ptr.is_null() {
            return;
        }
        let _guard = ThreadGuard::enter();
        // SAFETY: the swap transfers this wrapper's single native reference to this call.
        unsafe { libre_sys::cdma_libre_sipsess_deref(ptr) };
    }
}

impl Drop for OutboundSipSession {
    fn drop(&mut self) {
        self.abort();
    }
}

unsafe extern "C" fn outbound_desc_handler(
    arg: *mut c_void,
    descp: *mut *mut libre_sys::mbuf,
) -> c_int {
    if arg.is_null() || descp.is_null() {
        return EINVAL;
    }

    // SAFETY: arg is the OutboundSipSessionState retained by OutboundSipSession.
    let state = unsafe { &*(arg as *const OutboundSipSessionState) };
    let sdp = state.sdp.lock().unwrap_or_else(|e| e.into_inner()).clone();
    // SAFETY: descp is a valid out pointer from libre.
    unsafe { set_desc(descp, &sdp) }
}

/// Builds an mbuf from `sdp` for libre. The mbuf ownership transfers to libre.
///
/// # Safety
/// `descp` must be a valid out pointer.
unsafe fn set_desc(descp: *mut *mut libre_sys::mbuf, sdp: &CStr) -> c_int {
    // SAFETY: sdp is a valid C string.
    let mbuf = unsafe { libre_sys::cdma_libre_mbuf_from_str(sdp.as_ptr()) };
    if mbuf.is_null() {
        return ENOMEM;
    }
    // SAFETY: descp is valid per the caller.
    unsafe {
        *descp = mbuf;
    }
    0
}

fn modify_session(ptr: *mut libre_sys::sipsess, sdp: &CStr) -> Result<()> {
    if !libre_sys::LIBRE_AVAILABLE {
        return Err(Error::NativeUnavailable);
    }
    if ptr.is_null() {
        return Err(Error::Native {
            operation: "cdma_libre_sipsess_modify",
            status: EINVAL,
        });
    }
    let _guard = ThreadGuard::enter();
    // SAFETY: sdp is a valid C string. The shim releases the mbuf.
    let mbuf = unsafe { libre_sys::cdma_libre_mbuf_from_str(sdp.as_ptr()) };
    if mbuf.is_null() {
        return Err(Error::Native {
            operation: "cdma_libre_mbuf_from_str",
            status: ENOMEM,
        });
    }
    // SAFETY: ptr is a live sipsess held by the caller's wrapper.
    let status = unsafe { libre_sys::cdma_libre_sipsess_modify(ptr, mbuf) };
    native_status("cdma_libre_sipsess_modify", status)
}

fn body_slice<'a>(body: *const u8, body_len: usize) -> &'a [u8] {
    if body.is_null() || body_len == 0 {
        &[]
    } else {
        // SAFETY: body/body_len describe libre's message buffer for the callback.
        unsafe { std::slice::from_raw_parts(body, body_len) }
    }
}

unsafe extern "C" fn outbound_offer_handler(
    arg: *mut c_void,
    body: *const u8,
    body_len: usize,
    descp: *mut *mut libre_sys::mbuf,
) -> c_int {
    if arg.is_null() || descp.is_null() {
        return EINVAL;
    }
    // SAFETY: arg is the OutboundSipSessionState retained by OutboundSipSession.
    let state = unsafe { &*(arg as *const OutboundSipSessionState) };
    let answer = state
        .handler
        .on_remote_offer(body_slice(body, body_len))
        .and_then(|sdp| CString::new(sdp).ok())
        .unwrap_or_else(|| state.sdp.lock().unwrap_or_else(|e| e.into_inner()).clone());
    // SAFETY: descp is a valid out pointer from libre.
    unsafe { set_desc(descp, &answer) }
}

unsafe extern "C" fn outbound_auth_handler(
    arg: *mut c_void,
    realm: *const c_char,
    usernamep: *mut *mut c_char,
    passwordp: *mut *mut c_char,
) -> c_int {
    if arg.is_null() || usernamep.is_null() || passwordp.is_null() {
        return EINVAL;
    }

    // SAFETY: arg is the OutboundSipSessionState retained by OutboundSipSession.
    let state = unsafe { &*(arg as *const OutboundSipSessionState) };
    let Some(auth) = state.auth.as_ref() else {
        return EINVAL;
    };

    let realm = if realm.is_null() {
        None
    } else {
        // SAFETY: realm is a NUL-terminated C string owned by libre for this callback.
        unsafe { CStr::from_ptr(realm) }.to_str().ok()
    };
    state.handler.on_auth_challenge(realm);

    let username = match CString::new(auth.username.as_str()) {
        Ok(value) => value,
        Err(_) => return EINVAL,
    };
    let password = match CString::new(auth.password.as_str()) {
        Ok(value) => value,
        Err(_) => return EINVAL,
    };

    // SAFETY: output pointers are provided by libre; cdma_libre_strdup allocates
    // with libre's allocator so libre can release the returned strings.
    let status = unsafe { libre_sys::cdma_libre_strdup(usernamep, username.as_ptr()) };
    if status != 0 {
        return status;
    }

    // SAFETY: same as above for the password output pointer.
    unsafe { libre_sys::cdma_libre_strdup(passwordp, password.as_ptr()) }
}

unsafe extern "C" fn registration_auth_handler(
    arg: *mut c_void,
    realm: *const c_char,
    usernamep: *mut *mut c_char,
    passwordp: *mut *mut c_char,
) -> c_int {
    if arg.is_null() || usernamep.is_null() || passwordp.is_null() {
        return EINVAL;
    }

    // SAFETY: arg is the SipRegistrationState retained by SipRegistration.
    let state = unsafe { &*(arg as *const SipRegistrationState) };
    let Some(auth) = state.auth.as_ref() else {
        return EINVAL;
    };

    let realm = if realm.is_null() {
        None
    } else {
        // SAFETY: realm is a NUL-terminated C string owned by libre for this callback.
        unsafe { CStr::from_ptr(realm) }.to_str().ok()
    };
    state.handler.on_auth_challenge(realm);

    let username = match CString::new(auth.username.as_str()) {
        Ok(value) => value,
        Err(_) => return EINVAL,
    };
    let password = match CString::new(auth.password.as_str()) {
        Ok(value) => value,
        Err(_) => return EINVAL,
    };

    // SAFETY: output pointers are provided by libre; cdma_libre_strdup allocates
    // with libre's allocator so libre can release the returned strings.
    let status = unsafe { libre_sys::cdma_libre_strdup(usernamep, username.as_ptr()) };
    if status != 0 {
        return status;
    }

    // SAFETY: same as above for the password output pointer.
    unsafe { libre_sys::cdma_libre_strdup(passwordp, password.as_ptr()) }
}

unsafe extern "C" fn registration_response_handler(
    arg: *mut c_void,
    err: c_int,
    scode: u16,
    reason: *const u8,
    reason_len: usize,
) {
    if arg.is_null() {
        return;
    }

    // SAFETY: arg is the SipRegistrationState retained by SipRegistration.
    let state = unsafe { &*(arg as *const SipRegistrationState) };
    let reason = if reason.is_null() || reason_len == 0 {
        None
    } else {
        // SAFETY: reason/reason_len are valid for the duration of this callback.
        Some(
            String::from_utf8_lossy(unsafe { std::slice::from_raw_parts(reason, reason_len) })
                .into_owned(),
        )
    };

    state.handler.on_event(SipRegistrationEvent::Response {
        error: err,
        sip_status: scode,
        reason,
    });
}

unsafe extern "C" fn outbound_answer_handler(
    arg: *mut c_void,
    scode: u16,
    body: *const u8,
    body_len: usize,
) {
    if arg.is_null() {
        return;
    }

    // SAFETY: arg is the OutboundSipSessionState retained by OutboundSipSession.
    let state = unsafe { &*(arg as *const OutboundSipSessionState) };
    // The answer to a later re-INVITE of ours is not a second call answer.
    if state.answered.swap(true, Ordering::AcqRel) {
        return;
    }
    let sdp = body_slice(body, body_len).to_vec();

    state.handler.on_event(OutboundSipSessionEvent::Answer {
        session_id: state.session_id.clone(),
        sip_status: scode,
        sdp,
    });
}

unsafe extern "C" fn outbound_progress_handler(
    arg: *mut c_void,
    scode: u16,
    body: *const u8,
    body_len: usize,
) {
    if arg.is_null() {
        return;
    }

    // SAFETY: arg is the OutboundSipSessionState retained by OutboundSipSession.
    let state = unsafe { &*(arg as *const OutboundSipSessionState) };
    let sdp = if body.is_null() || body_len == 0 {
        Vec::new()
    } else {
        // SAFETY: body/body_len are valid for the duration of this callback.
        unsafe { std::slice::from_raw_parts(body, body_len) }.to_vec()
    };

    state.handler.on_event(OutboundSipSessionEvent::Progress {
        session_id: state.session_id.clone(),
        sip_status: scode,
        sdp,
    });
}

unsafe extern "C" fn outbound_established_handler(arg: *mut c_void, scode: u16) {
    if arg.is_null() {
        return;
    }

    // SAFETY: arg is the OutboundSipSessionState retained by OutboundSipSession.
    let state = unsafe { &*(arg as *const OutboundSipSessionState) };
    state
        .handler
        .on_event(OutboundSipSessionEvent::Established {
            session_id: state.session_id.clone(),
            sip_status: scode,
        });
}

unsafe extern "C" fn outbound_close_handler(arg: *mut c_void, err: c_int, scode: u16) {
    if arg.is_null() {
        return;
    }

    // SAFETY: arg is the OutboundSipSessionState retained by OutboundSipSession.
    let state = unsafe { &*(arg as *const OutboundSipSessionState) };
    state.handler.on_event(OutboundSipSessionEvent::Closed {
        session_id: state.session_id.clone(),
        error: err,
        sip_status: scode,
    });
}

static OUTBOUND_SESSION_HANDLERS: libre_sys::cdma_libre_sipsess_handlers =
    libre_sys::cdma_libre_sipsess_handlers {
        desc: Some(outbound_desc_handler),
        auth: Some(outbound_auth_handler),
        answer: Some(outbound_answer_handler),
        progress: Some(outbound_progress_handler),
        established: Some(outbound_established_handler),
        close: Some(outbound_close_handler),
        offer: Some(outbound_offer_handler),
    };

static SIP_REGISTRATION_HANDLERS: libre_sys::cdma_libre_sipreg_handlers =
    libre_sys::cdma_libre_sipreg_handlers {
        auth: Some(registration_auth_handler),
        response: Some(registration_response_handler),
    };

// ---- Inbound SIP support ----

/// Borrowed handle to an inbound SIP message. Refcounted via `mem_ref` so the
/// underlying `sip_msg` stays alive until this is dropped.
pub struct InboundSipMessage {
    ptr: NonNull<libre_sys::sip_msg>,
}

// SAFETY: libre's mem allocator is internally thread-safe; deref runs under
// ThreadGuard.
unsafe impl Send for InboundSipMessage {}
unsafe impl Sync for InboundSipMessage {}

const INBOUND_MSG_FIELD_BUF: usize = 256;
const INBOUND_MSG_BODY_BUF: usize = 4096;

impl InboundSipMessage {
    /// SAFETY: `msg` must point to a valid `sip_msg` provided by libre for the
    /// duration of this call.
    unsafe fn from_borrowed(msg: *const libre_sys::sip_msg) -> Option<Self> {
        if !libre_sys::LIBRE_AVAILABLE || msg.is_null() {
            return None;
        }
        let _guard = ThreadGuard::enter();
        let bumped = unsafe { libre_sys::cdma_libre_sip_msg_ref(msg) };
        NonNull::new(bumped as *mut libre_sys::sip_msg).map(|ptr| Self { ptr })
    }

    fn copy_field(
        &self,
        copier: unsafe extern "C" fn(*const libre_sys::sip_msg, *mut c_char, usize) -> c_int,
    ) -> Option<String> {
        let _guard = ThreadGuard::enter();
        let mut buf = [0u8; INBOUND_MSG_FIELD_BUF];
        // SAFETY: ptr is valid; buf is a writable region of the declared length.
        let n = unsafe {
            copier(
                self.ptr.as_ptr(),
                buf.as_mut_ptr() as *mut c_char,
                buf.len(),
            )
        };
        if n <= 0 {
            return None;
        }
        let n = n as usize;
        Some(String::from_utf8_lossy(&buf[..n]).into_owned())
    }

    pub fn request_uri_user(&self) -> Option<String> {
        self.copy_field(libre_sys::cdma_libre_sip_msg_ruri_user)
    }

    pub fn from_user(&self) -> Option<String> {
        self.copy_field(libre_sys::cdma_libre_sip_msg_from_user)
    }

    pub fn from_display(&self) -> Option<String> {
        self.copy_field(libre_sys::cdma_libre_sip_msg_from_display)
    }

    pub fn to_user(&self) -> Option<String> {
        self.copy_field(libre_sys::cdma_libre_sip_msg_to_user)
    }

    pub fn source_ip(&self) -> Option<String> {
        self.copy_field(libre_sys::cdma_libre_sip_msg_source_ip)
    }

    /// The value of the first header called `name`.
    pub fn header(&self, name: &str) -> Option<String> {
        let name = std::ffi::CString::new(name).ok()?;
        let _guard = ThreadGuard::enter();
        let mut buf = [0u8; INBOUND_MSG_FIELD_BUF];
        // SAFETY: ptr is valid, name is NUL-terminated and buf is writable.
        let n = unsafe {
            libre_sys::cdma_libre_sip_msg_header(
                self.ptr.as_ptr(),
                name.as_ptr(),
                buf.as_mut_ptr() as *mut c_char,
                buf.len(),
            )
        };
        if n <= 0 {
            return None;
        }
        Some(String::from_utf8_lossy(&buf[..n as usize]).into_owned())
    }

    pub fn transaction_key(&self) -> Option<String> {
        self.copy_field(libre_sys::cdma_libre_sip_msg_transaction)
    }

    pub fn body(&self) -> Vec<u8> {
        let _guard = ThreadGuard::enter();
        let mut buf = vec![0u8; INBOUND_MSG_BODY_BUF];
        // SAFETY: ptr is valid; buf is writable.
        let n = unsafe {
            libre_sys::cdma_libre_sip_msg_body(self.ptr.as_ptr(), buf.as_mut_ptr(), buf.len())
        };
        if n <= 0 {
            return Vec::new();
        }
        buf.truncate(n as usize);
        buf
    }

    pub(crate) fn as_ptr(&self) -> *const libre_sys::sip_msg {
        self.ptr.as_ptr()
    }
}

impl Drop for InboundSipMessage {
    fn drop(&mut self) {
        if !libre_sys::LIBRE_AVAILABLE {
            return;
        }
        let _guard = ThreadGuard::enter();
        // SAFETY: ptr was bumped via cdma_libre_sip_msg_ref in from_borrowed.
        unsafe { libre_sys::cdma_libre_sip_msg_deref(self.ptr.as_ptr()) };
    }
}

/// Fires once per inbound INVITE arriving on the listening socket.
pub trait InboundSipSessionHandler: Send + Sync + 'static {
    fn on_invite(&self, msg: InboundSipMessage);
}

struct InboundListenerState {
    handler: Arc<dyn InboundSipSessionHandler>,
}

unsafe extern "C" fn inbound_invite_handler(arg: *mut c_void, msg: *const libre_sys::sip_msg) {
    if arg.is_null() {
        return;
    }
    // SAFETY: arg is the InboundListenerState retained by InboundListener.
    let state = unsafe { &*(arg as *const InboundListenerState) };
    // SAFETY: msg is valid for the duration of the callback.
    let Some(owned) = (unsafe { InboundSipMessage::from_borrowed(msg) }) else {
        return;
    };
    state.handler.on_invite(owned);
}

static INBOUND_LISTENER_HANDLERS: libre_sys::cdma_libre_inbound_sipsess_handlers =
    libre_sys::cdma_libre_inbound_sipsess_handlers {
        invite: Some(inbound_invite_handler),
    };

/// Lifetime guard for the inbound listener context. Must outlive the
/// `SipSessionSocket` returned alongside it.
pub struct InboundListener {
    _ctx: Box<libre_sys::cdma_libre_inbound_sipsess_ctx>,
    _state: Box<InboundListenerState>,
}

// SAFETY: InboundListener owns boxed state retained for the listener's lifetime.
unsafe impl Send for InboundListener {}
unsafe impl Sync for InboundListener {}

impl SipSessionSocket {
    /// Like [`SipSessionSocket::listen`] but wires an inbound INVITE callback.
    /// The returned `InboundListener` retains the callback state and must
    /// outlive the socket.
    pub fn listen_with_inbound_handler(
        stack: &SipStack,
        handler: Arc<dyn InboundSipSessionHandler>,
    ) -> Result<(Self, InboundListener)> {
        if !libre_sys::LIBRE_AVAILABLE {
            return Err(Error::NativeUnavailable);
        }

        let mut state = Box::new(InboundListenerState { handler });
        let mut ctx = Box::new(libre_sys::cdma_libre_inbound_sipsess_ctx {
            handlers: &INBOUND_LISTENER_HANDLERS,
            arg: state.as_mut() as *mut InboundListenerState as *mut c_void,
        });

        let _guard = ThreadGuard::enter();
        let mut sock = std::ptr::null_mut();

        // SAFETY: sock is an out pointer, stack is valid, ctx is retained by
        // the returned InboundListener.
        let status = unsafe {
            libre_sys::cdma_libre_sipsess_listen_with_handler(
                &mut sock,
                stack.as_ptr(),
                ctx.as_mut() as *mut libre_sys::cdma_libre_inbound_sipsess_ctx,
            )
        };
        native_status("cdma_libre_sipsess_listen_with_handler", status)?;

        let ptr = NonNull::new(sock).ok_or(Error::Native {
            operation: "cdma_libre_sipsess_listen_with_handler",
            status: -1,
        })?;

        Ok((
            Self { ptr },
            InboundListener {
                _ctx: ctx,
                _state: state,
            },
        ))
    }
}

/// RFC 3842 message-summary NOTIFY. Returns the final response status.
pub trait MessageSummaryHandler: Send + Sync + 'static {
    fn on_message_summary(&self, msg: &InboundSipMessage) -> u16;
}

struct MessageSummaryState {
    handler: Arc<dyn MessageSummaryHandler>,
}

const SIP_STATUS_SERVER_ERROR: u16 = 500;

unsafe extern "C" fn message_summary_handler(
    arg: *mut c_void,
    msg: *const libre_sys::sip_msg,
) -> u16 {
    if arg.is_null() {
        return SIP_STATUS_SERVER_ERROR;
    }
    // SAFETY: arg is the MessageSummaryState retained by MessageSummaryListener.
    let state = unsafe { &*(arg as *const MessageSummaryState) };
    // SAFETY: msg is valid for the duration of the callback.
    let Some(owned) = (unsafe { InboundSipMessage::from_borrowed(msg) }) else {
        return SIP_STATUS_SERVER_ERROR;
    };
    state.handler.on_message_summary(&owned)
}

/// Must be dropped before the SIP stack.
pub struct MessageSummaryListener {
    ptr: NonNull<libre_sys::sip_lsnr>,
    _ctx: Box<libre_sys::cdma_libre_message_summary_ctx>,
    _state: Box<MessageSummaryState>,
}

// SAFETY: the listener is created and dropped under ThreadGuard, and its
// context is only read by the libre thread.
unsafe impl Send for MessageSummaryListener {}
unsafe impl Sync for MessageSummaryListener {}

impl MessageSummaryListener {
    pub fn listen(stack: &SipStack, handler: Arc<dyn MessageSummaryHandler>) -> Result<Self> {
        if !libre_sys::LIBRE_AVAILABLE {
            return Err(Error::NativeUnavailable);
        }
        let mut state = Box::new(MessageSummaryState { handler });
        let mut ctx = Box::new(libre_sys::cdma_libre_message_summary_ctx {
            notify: Some(message_summary_handler),
            arg: state.as_mut() as *mut MessageSummaryState as *mut c_void,
            sip: std::ptr::null_mut(),
        });
        let _guard = ThreadGuard::enter();
        let mut listener = std::ptr::null_mut();
        // SAFETY: listener is an out pointer, stack is valid and ctx is
        // retained by the returned listener.
        let status = unsafe {
            libre_sys::cdma_libre_sip_message_summary_listen(
                &mut listener,
                stack.as_ptr(),
                ctx.as_mut() as *mut libre_sys::cdma_libre_message_summary_ctx,
            )
        };
        native_status("cdma_libre_sip_message_summary_listen", status)?;
        let ptr = NonNull::new(listener).ok_or(Error::Native {
            operation: "cdma_libre_sip_message_summary_listen",
            status: -1,
        })?;
        Ok(Self {
            ptr,
            _ctx: ctx,
            _state: state,
        })
    }
}

impl Drop for MessageSummaryListener {
    fn drop(&mut self) {
        let _guard = ThreadGuard::enter();
        // SAFETY: the listener is owned by this wrapper.
        unsafe { libre_sys::cdma_libre_sip_message_summary_deref(self.ptr.as_ptr()) };
    }
}

/// Sends a stateless SIP response to an inbound message without creating a
/// session. Use for early rejections (404/488/503) and the unconditional 100
/// Trying.
pub fn sip_treply(
    stack: &SipStack,
    msg: &InboundSipMessage,
    sip_status: u16,
    reason: &str,
) -> Result<()> {
    if !libre_sys::LIBRE_AVAILABLE {
        return Err(Error::NativeUnavailable);
    }

    let reason = CString::new(reason)?;
    let _guard = ThreadGuard::enter();
    // SAFETY: stack and msg are valid; reason is a NUL-terminated C string.
    let status = unsafe {
        libre_sys::cdma_libre_sip_treply(stack.as_ptr(), msg.as_ptr(), sip_status, reason.as_ptr())
    };
    native_status("cdma_libre_sip_treply", status)
}

/// Per-session event handler for an accepted inbound call.
pub trait InboundSipSessionEventHandler: Send + Sync + 'static {
    fn on_established(&self, _sip_status: u16) {}
    fn on_closed(&self, _error: i32, _sip_status: u16) {}

    /// A re-INVITE offer from the peer. Returns the SDP answer, or `None` to
    /// answer with the current local SDP.
    fn on_remote_offer(&self, _sdp: &[u8]) -> Option<String> {
        None
    }
}

struct InboundSipSessionState {
    handler: Arc<dyn InboundSipSessionEventHandler>,
    ctx: libre_sys::cdma_libre_sipsess_ctx,
    /// The current local SDP, used to answer re-INVITEs.
    sdp: Mutex<Option<CString>>,
}

unsafe extern "C" fn inbound_session_offer(
    arg: *mut c_void,
    body: *const u8,
    body_len: usize,
    descp: *mut *mut libre_sys::mbuf,
) -> c_int {
    if arg.is_null() || descp.is_null() {
        return EINVAL;
    }
    // SAFETY: InboundSipSession retains this boxed state through native session destruction.
    let state = unsafe { &*(arg as *const InboundSipSessionState) };
    let answer = state
        .handler
        .on_remote_offer(body_slice(body, body_len))
        .and_then(|sdp| CString::new(sdp).ok())
        .or_else(|| state.sdp.lock().unwrap_or_else(|e| e.into_inner()).clone());
    match answer {
        // SAFETY: descp is a valid out pointer from libre.
        Some(answer) => unsafe { set_desc(descp, &answer) },
        None => EINVAL,
    }
}

unsafe extern "C" fn inbound_session_established(arg: *mut c_void, scode: u16) {
    if arg.is_null() {
        return;
    }
    // SAFETY: InboundSipSession retains this boxed state through native session destruction.
    let state = unsafe { &*(arg as *const InboundSipSessionState) };
    state.handler.on_established(scode);
}

unsafe extern "C" fn inbound_session_close(arg: *mut c_void, err: c_int, scode: u16) {
    if arg.is_null() {
        return;
    }
    // SAFETY: InboundSipSession retains callback state until native session destruction finishes.
    let state = unsafe { &*(arg as *const InboundSipSessionState) };
    state.handler.on_closed(err, scode);
}

static INBOUND_SESSION_HANDLERS: libre_sys::cdma_libre_sipsess_handlers =
    libre_sys::cdma_libre_sipsess_handlers {
        desc: None,
        auth: None,
        answer: None,
        progress: None,
        established: Some(inbound_session_established),
        close: Some(inbound_session_close),
        offer: Some(inbound_session_offer),
    };

pub struct InboundSipSession {
    ptr: NonNull<libre_sys::sipsess>,
    _state: Box<InboundSipSessionState>,
}

// SAFETY: ThreadGuard serializes C access and the wrapper retains callback state through destruction.
unsafe impl Send for InboundSipSession {}
unsafe impl Sync for InboundSipSession {}

impl InboundSipSession {
    /// Accept the inbound INVITE with a 1xx provisional. If `sdp_answer` is
    /// `Some`, the SDP body is sent with the provisional (early-media
    /// negotiation); the same SDP should be echoed in the final `answer`.
    pub fn accept(
        socket: &SipSessionSocket,
        msg: &InboundSipMessage,
        sip_status: u16,
        reason: &str,
        contact_user: &str,
        sdp_answer: Option<&str>,
        handler: Arc<dyn InboundSipSessionEventHandler>,
    ) -> Result<Self> {
        if !libre_sys::LIBRE_AVAILABLE {
            return Err(Error::NativeUnavailable);
        }

        let contact_user = CString::new(contact_user)?;
        let reason = CString::new(reason)?;

        let mut state = Box::new(InboundSipSessionState {
            handler,
            ctx: libre_sys::cdma_libre_sipsess_ctx {
                handlers: &INBOUND_SESSION_HANDLERS,
                arg: std::ptr::null_mut(),
            },
            sdp: Mutex::new(sdp_answer.and_then(|sdp| CString::new(sdp).ok())),
        });
        let state_ptr: *mut InboundSipSessionState = state.as_mut();
        state.ctx.arg = state_ptr as *mut c_void;
        let ctx_ptr = &mut state.ctx as *mut libre_sys::cdma_libre_sipsess_ctx;

        let _guard = ThreadGuard::enter();
        let desc_mbuf = match sdp_answer {
            Some(sdp) => {
                let cstr = match CString::new(sdp) {
                    Ok(c) => c,
                    Err(e) => return Err(e.into()),
                };
                // SAFETY: cstr is NUL-terminated; libre takes ownership of the mbuf.
                let mbuf = unsafe { libre_sys::cdma_libre_mbuf_from_str(cstr.as_ptr()) };
                if mbuf.is_null() {
                    return Err(Error::Native {
                        operation: "cdma_libre_mbuf_from_str",
                        status: ENOMEM,
                    });
                }
                mbuf
            }
            None => std::ptr::null_mut(),
        };
        let mut sess = std::ptr::null_mut();
        // SAFETY: callback state remains boxed through native session destruction.
        let status = unsafe {
            libre_sys::cdma_libre_sipsess_accept(
                &mut sess,
                socket.as_ptr(),
                msg.as_ptr(),
                sip_status,
                reason.as_ptr(),
                contact_user.as_ptr(),
                desc_mbuf,
                ctx_ptr,
            )
        };
        native_status("cdma_libre_sipsess_accept", status)?;
        let ptr = NonNull::new(sess).ok_or(Error::Native {
            operation: "cdma_libre_sipsess_accept",
            status: -1,
        })?;
        Ok(Self { ptr, _state: state })
    }

    /// Send the final 2xx response with the SDP answer body.
    pub fn answer(&self, sip_status: u16, reason: &str, sdp_answer: &str) -> Result<()> {
        if !libre_sys::LIBRE_AVAILABLE {
            return Err(Error::NativeUnavailable);
        }
        let reason = CString::new(reason)?;
        let answer_cstr = CString::new(sdp_answer)?;
        *self._state.sdp.lock().unwrap_or_else(|e| e.into_inner()) = Some(answer_cstr.clone());
        let _guard = ThreadGuard::enter();
        // SAFETY: answer_cstr is NUL-terminated; mbuf ownership transfers to libre.
        let mbuf = unsafe { libre_sys::cdma_libre_mbuf_from_str(answer_cstr.as_ptr()) };
        if mbuf.is_null() {
            return Err(Error::Native {
                operation: "cdma_libre_mbuf_from_str",
                status: ENOMEM,
            });
        }
        // SAFETY: ptr is a valid sipsess; reason is NUL-terminated.
        let status = unsafe {
            libre_sys::cdma_libre_sipsess_answer(
                self.ptr.as_ptr(),
                sip_status,
                reason.as_ptr(),
                mbuf,
            )
        };
        native_status("cdma_libre_sipsess_answer", status)
    }

    /// Sends a re-INVITE with `sdp` as the new offer. Later re-INVITEs from
    /// the peer are answered with it too.
    pub fn modify(&self, sdp: &str) -> Result<()> {
        let sdp = CString::new(sdp)?;
        *self._state.sdp.lock().unwrap_or_else(|e| e.into_inner()) = Some(sdp.clone());
        modify_session(self.ptr.as_ptr(), &sdp)
    }

    /// Send a 1xx provisional from this session (typically 180 Ringing).
    pub fn progress(&self, sip_status: u16, reason: &str) -> Result<()> {
        if !libre_sys::LIBRE_AVAILABLE {
            return Err(Error::NativeUnavailable);
        }
        let reason = CString::new(reason)?;
        let _guard = ThreadGuard::enter();
        // SAFETY: ptr is a valid sipsess; reason is NUL-terminated.
        let status = unsafe {
            libre_sys::cdma_libre_sipsess_progress(self.ptr.as_ptr(), sip_status, reason.as_ptr())
        };
        native_status("cdma_libre_sipsess_progress", status)
    }

    /// Send a final 4xx/5xx/6xx rejection from this session. Consumes the
    /// session.
    pub fn reject(self, sip_status: u16, reason: &str) -> Result<()> {
        if !libre_sys::LIBRE_AVAILABLE {
            return Err(Error::NativeUnavailable);
        }
        let reason = CString::new(reason)?;
        let _guard = ThreadGuard::enter();
        // SAFETY: ptr is a valid sipsess owned by self; reason is NUL-terminated.
        let status = unsafe {
            libre_sys::cdma_libre_sipsess_reject(self.ptr.as_ptr(), sip_status, reason.as_ptr())
        };
        native_status("cdma_libre_sipsess_reject", status)
    }
}

impl Drop for InboundSipSession {
    fn drop(&mut self) {
        if !libre_sys::LIBRE_AVAILABLE {
            return;
        }
        let _guard = ThreadGuard::enter();
        // SAFETY: ptr is owned by this wrapper.
        unsafe { libre_sys::cdma_libre_sipsess_deref(self.ptr.as_ptr()) };
    }
}

#[cfg(test)]
mod tests {
    use super::{SipCredentials, Transport};

    #[test]
    fn parses_supported_transports() {
        assert_eq!(Transport::try_from("udp"), Ok(Transport::Udp));
        assert_eq!(Transport::try_from("TCP"), Ok(Transport::Tcp));
        assert_eq!(Transport::try_from(" tls "), Ok(Transport::Tls));
    }

    #[test]
    fn rejects_unknown_transport() {
        assert!(Transport::try_from("sctp").is_err());
    }

    #[test]
    fn sip_credentials_debug_redacts_password() {
        let credentials = SipCredentials {
            username: "trunk-user".to_string(),
            password: "secret".to_string(),
        };
        let debug = format!("{credentials:?}");

        assert!(debug.contains("trunk-user"));
        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains("secret"));
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SipUserAgentConfig {
    pub listen_addr: SocketAddr,
    pub transport: Transport,
    pub user_agent: String,
}

impl SipUserAgentConfig {
    pub fn new(
        listen_addr: SocketAddr,
        transport: Transport,
        user_agent: impl Into<String>,
    ) -> Self {
        Self {
            listen_addr,
            transport,
            user_agent: user_agent.into(),
        }
    }
}
