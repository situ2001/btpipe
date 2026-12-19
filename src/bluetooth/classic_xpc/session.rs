use super::Role;
use crate::stream_wake;
use block2::{Block, RcBlock};
use std::{
    ffi::{CStr, c_char, c_int, c_void},
    io,
    marker::PhantomData,
    os::fd::{FromRawFd, OwnedFd},
    ptr::{self, NonNull},
    sync::mpsc::{self, Receiver, RecvTimeoutError},
    time::Instant,
};

type Raw = *mut c_void;
type Incoming = Block<dyn Fn(Raw)>;
type Reply = Block<dyn Fn(Raw, Raw)>;

unsafe extern "C" {
    fn xpc_session_create_mach_service(
        service: *const c_char,
        queue: Raw,
        flags: u64,
        error: *mut Raw,
    ) -> Raw;
    fn xpc_session_set_incoming_message_handler(session: Raw, handler: &Incoming);
    fn xpc_session_set_cancel_handler(session: Raw, handler: &Incoming);
    fn xpc_session_activate(session: Raw, error: *mut Raw) -> bool;
    fn xpc_session_cancel(session: Raw);
    fn xpc_session_send_message(session: Raw, message: Raw) -> Raw;
    fn xpc_session_send_message_with_reply_async(session: Raw, message: Raw, reply: &Reply);
    fn xpc_rich_error_can_retry(error: Raw) -> bool;
    fn xpc_rich_error_copy_description(error: Raw) -> *mut c_char;

    fn xpc_release(object: Raw);
    fn xpc_dictionary_create(keys: *const *const c_char, values: *const Raw, count: usize) -> Raw;
    fn xpc_dictionary_set_int64(dictionary: Raw, key: *const c_char, value: i64);
    fn xpc_dictionary_set_string(dictionary: Raw, key: *const c_char, value: *const c_char);
    fn xpc_dictionary_set_uuid(dictionary: Raw, key: *const c_char, value: *const u8);
    fn xpc_dictionary_set_value(dictionary: Raw, key: *const c_char, value: Raw);
    fn xpc_dictionary_get_int64(dictionary: Raw, key: *const c_char) -> i64;
    fn xpc_dictionary_get_dictionary(dictionary: Raw, key: *const c_char) -> Raw;
    fn xpc_dictionary_get_uuid(dictionary: Raw, key: *const c_char) -> *const [u8; 16];
    fn xpc_dictionary_dup_fd(dictionary: Raw, key: *const c_char) -> c_int;
    fn xpc_get_type(object: Raw) -> *const c_void;
    static _xpc_type_dictionary: c_void;
}

struct OwnedObject(NonNull<c_void>);

impl OwnedObject {
    fn new(raw: Raw) -> Option<Self> {
        NonNull::new(raw).map(Self)
    }

    fn raw(&self) -> Raw {
        self.0.as_ptr()
    }
}

impl Drop for OwnedObject {
    fn drop(&mut self) {
        // SAFETY: This instance owns one reference from a create/copy API.
        unsafe { xpc_release(self.raw()) };
    }
}

pub(super) struct Session(OwnedObject);

impl Session {
    pub(super) fn connect(
        service: &CStr,
        on_message: impl Fn(DictionaryRef<'_>) + Send + Sync + 'static,
        on_cancel: impl Fn(io::Error) + Send + Sync + 'static,
    ) -> io::Result<Self> {
        const INACTIVE: u64 = 1;
        let mut error = ptr::null_mut();
        // SAFETY: The service name is NUL-terminated, NULL selects the system
        // queue, and error points to a writable slot for a retained object.
        let raw = unsafe {
            xpc_session_create_mach_service(service.as_ptr(), ptr::null_mut(), INACTIVE, &mut error)
        };
        let Some(session) = OwnedObject::new(raw) else {
            return Err(take_error(error, "create Classic XPC session"));
        };

        let incoming = RcBlock::new(move |raw| {
            let _ = with_dictionary(raw, &on_message);
        });
        let cancel = RcBlock::new(move |raw| {
            on_cancel(rich_error(raw, "Classic XPC session cancelled"));
        });
        // SAFETY: The session is inactive. XPC retains the blocks, whose captures
        // are owned and thread-safe. Activation failure cancels the session.
        let activated = unsafe {
            xpc_session_set_incoming_message_handler(session.raw(), &incoming);
            xpc_session_set_cancel_handler(session.raw(), &cancel);
            xpc_session_activate(session.raw(), &mut error)
        };
        if !activated {
            return Err(take_error(error, "activate Classic XPC session"));
        }
        Ok(Self(session))
    }

    pub(super) fn send(&self, message: &Dictionary) -> io::Result<()> {
        // SAFETY: The session was activated, and the message is a live dictionary.
        let error = unsafe { xpc_session_send_message(self.0.raw(), message.0.raw()) };
        if error.is_null() {
            Ok(())
        } else {
            Err(take_error(error, "send Classic XPC message"))
        }
    }

    pub(super) fn request<Value: Send + 'static>(
        &self,
        message: &Dictionary,
        deadline: Instant,
        role: &Role,
        operation: &'static str,
        decode: impl Fn(DictionaryRef<'_>) -> io::Result<Value> + Send + Sync + 'static,
    ) -> io::Result<Value> {
        let (sender, receiver) = mpsc::channel();
        let reply = RcBlock::new(move |message: Raw, error: Raw| {
            let result = if !error.is_null() {
                Err(rich_error(error, operation))
            } else {
                with_dictionary(message, &decode)
                    .unwrap_or_else(|| Err(io::Error::new(io::ErrorKind::InvalidData, operation)))
            };
            let _ = sender.send(result);
        });
        // SAFETY: The session and message are live, and XPC retains the block.
        // The block owns and shares only thread-safe Rust state.
        unsafe { xpc_session_send_message_with_reply_async(self.0.raw(), message.0.raw(), &reply) };
        receive(&receiver, deadline, role, operation)?
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: Session is constructed only after successful activation. XPC
        // retains the state needed to finish cancellation after this call.
        unsafe { xpc_session_cancel(self.0.raw()) };
    }
}

pub(super) fn receive<Value>(
    receiver: &Receiver<Value>,
    deadline: Instant,
    role: &Role,
    operation: &str,
) -> io::Result<Value> {
    loop {
        role.check_stop()?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        match receiver.recv_timeout(remaining.min(stream_wake::STOP_CHECK_INTERVAL)) {
            Ok(value) => return Ok(value),
            Err(RecvTimeoutError::Timeout) if Instant::now() < deadline => continue,
            Err(error) => {
                let kind = match error {
                    RecvTimeoutError::Timeout => io::ErrorKind::TimedOut,
                    RecvTimeoutError::Disconnected => io::ErrorKind::BrokenPipe,
                };
                return Err(io::Error::new(kind, format!("{operation}: {error}")));
            }
        }
    }
}

fn take_error(raw: Raw, operation: &str) -> io::Error {
    OwnedObject::new(raw).map_or_else(
        || io::Error::other(operation.to_owned()),
        |error| rich_error(error.raw(), operation),
    )
}

fn rich_error(raw: Raw, operation: &str) -> io::Error {
    // SAFETY: The caller holds the rich error for this call. The returned
    // description belongs to us and is released with free.
    let (retryable, description) = unsafe {
        (
            xpc_rich_error_can_retry(raw),
            xpc_rich_error_copy_description(raw),
        )
    };
    let kind = if retryable {
        io::ErrorKind::ConnectionReset
    } else {
        io::ErrorKind::Other
    };
    if description.is_null() {
        return io::Error::new(kind, operation.to_owned());
    }
    // SAFETY: The non-null description is a NUL-terminated allocation.
    let detail = unsafe {
        let detail = CStr::from_ptr(description).to_string_lossy().into_owned();
        libc::free(description.cast());
        detail
    };
    io::Error::new(kind, format!("{operation}: {detail}"))
}

pub(super) struct Dictionary(OwnedObject);

impl Dictionary {
    pub(super) fn new() -> io::Result<Self> {
        // SAFETY: Empty dictionary construction accepts NULL arrays.
        let raw = unsafe { xpc_dictionary_create(ptr::null(), ptr::null(), 0) };
        OwnedObject::new(raw)
            .map(Self)
            .ok_or_else(|| io::Error::other("create XPC dictionary"))
    }

    pub(super) fn set_integer(&mut self, key: &CStr, value: i64) {
        // SAFETY: The dictionary and NUL-terminated key are live.
        unsafe { xpc_dictionary_set_int64(self.0.raw(), key.as_ptr(), value) };
    }

    pub(super) fn set_string(&mut self, key: &CStr, value: &CStr) {
        // SAFETY: The dictionary and both NUL-terminated strings are live.
        unsafe { xpc_dictionary_set_string(self.0.raw(), key.as_ptr(), value.as_ptr()) };
    }

    pub(super) fn set_uuid(&mut self, key: &CStr, value: &[u8; 16]) {
        // SAFETY: The dictionary and key are live, and value holds one uuid_t.
        unsafe { xpc_dictionary_set_uuid(self.0.raw(), key.as_ptr(), value.as_ptr()) };
    }

    pub(super) fn set_dictionary(&mut self, key: &CStr, value: &Self) {
        // SAFETY: Both dictionaries and the key are live. XPC retains the value.
        unsafe { xpc_dictionary_set_value(self.0.raw(), key.as_ptr(), value.0.raw()) };
    }

    #[cfg(test)]
    pub(super) fn as_ref(&self) -> DictionaryRef<'_> {
        DictionaryRef {
            raw: self.0.raw(),
            lifetime: PhantomData,
        }
    }

    #[cfg(test)]
    pub(super) fn set_fd(&mut self, key: &CStr, fd: std::os::fd::BorrowedFd<'_>) {
        use std::os::fd::AsRawFd;
        unsafe extern "C" {
            fn xpc_dictionary_set_fd(dictionary: Raw, key: *const c_char, descriptor: c_int);
        }
        // SAFETY: Both the dictionary and descriptor are live. XPC copies the descriptor.
        unsafe { xpc_dictionary_set_fd(self.0.raw(), key.as_ptr(), fd.as_raw_fd()) };
    }
}

#[derive(Clone, Copy)]
pub(super) struct DictionaryRef<'a> {
    raw: Raw,
    lifetime: PhantomData<&'a c_void>,
}

fn with_dictionary<Value>(
    raw: Raw,
    decode: impl FnOnce(DictionaryRef<'_>) -> Value,
) -> Option<Value> {
    // SAFETY: XPC keeps a non-null callback object live until this callback returns.
    let is_dictionary =
        !raw.is_null() && unsafe { xpc_get_type(raw) == &raw const _xpc_type_dictionary };
    is_dictionary.then(|| {
        decode(DictionaryRef {
            raw,
            lifetime: PhantomData,
        })
    })
}

impl DictionaryRef<'_> {
    pub(super) fn integer(self, key: &CStr) -> i64 {
        // SAFETY: Decoders use this method on verified or typed XPC dictionaries.
        unsafe { xpc_dictionary_get_int64(self.raw, key.as_ptr()) }
    }

    pub(super) fn dictionary(self, key: &CStr) -> Option<Self> {
        // SAFETY: The dictionary and NUL-terminated key are live. The child
        // borrows the same lifetime as the parent.
        let raw = unsafe { xpc_dictionary_get_dictionary(self.raw, key.as_ptr()) };
        (!raw.is_null()).then_some(Self { raw, ..self })
    }

    pub(super) fn uuid(self, key: &CStr) -> Option<[u8; 16]> {
        // SAFETY: The dictionary and key are live. XPC returns NULL or storage
        // for one uuid_t, which we copy before leaving the callback.
        unsafe {
            xpc_dictionary_get_uuid(self.raw, key.as_ptr())
                .as_ref()
                .copied()
        }
    }

    pub(super) fn duplicate_fd(self, key: &CStr) -> io::Result<OwnedFd> {
        // SAFETY: The dictionary and NUL-terminated key are live.
        let fd = unsafe { xpc_dictionary_dup_fd(self.raw, key.as_ptr()) };
        if fd < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "missing L2CAP socket",
            ));
        }
        // SAFETY: xpc_dictionary_dup_fd transfers the new descriptor to the caller.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }
}
