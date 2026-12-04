//! An API for interfacing with `kqueue`.

use crate::buffer::Buffer;
use crate::fd::{AsFd, OwnedFd, RawFd};
use crate::pid::Pid;
use crate::signal::Signal;
use crate::timespec::Timespec;
use crate::{backend, io};

use backend::c::{self, intptr_t, kevent as kevent_t, uintptr_t};
use backend::event::syscalls;

use core::mem::zeroed;
use core::time::Duration;

/// A `kqueue` event for use with [`kevent`].
#[repr(transparent)]
#[derive(Copy, Clone)]
pub struct Event {
    // The layout varies between BSDs and macOS.
    inner: kevent_t,
}

#[cfg(target_os = "netbsd")]
fn netbsd_has_timer_unit_flags() -> bool {
    use core::mem::MaybeUninit;

    let mut info = MaybeUninit::<c::utsname>::uninit();
    // SAFETY: uname initializes the output on success.
    let info = unsafe {
        if c::uname(info.as_mut_ptr()) != 0 {
            return false;
        }
        info.assume_init()
    };
    // The release starts with the decimal major version (e.g. "10.1").
    let major = info
        .release
        .iter()
        .map(|&byte| byte as u8)
        .take_while(u8::is_ascii_digit)
        .fold(0_u32, |n, digit| {
            n.saturating_mul(10).saturating_add(u32::from(digit - b'0'))
        });
    major >= 10
}

#[cfg(any(apple, target_os = "freebsd", target_os = "netbsd"))]
fn exact_timer_value(timer: Option<Duration>) -> (u128, u32) {
    match timer {
        None => (intptr_t::MAX as u128, c::NOTE_SECONDS),
        Some(timer) => {
            let fraction = timer.subsec_nanos();
            if fraction == 0 {
                (timer.as_secs().into(), c::NOTE_SECONDS)
            } else if fraction % 1_000_000 == 0 {
                (timer.as_millis(), 0) // Default native unit.
            } else if fraction % 1_000 == 0 {
                (timer.as_micros(), c::NOTE_USECONDS)
            } else {
                (timer.as_nanos(), c::NOTE_NSECONDS)
            }
        }
    }
}

fn decode_timer_interval(data: u64, flags: u32) -> Option<Duration> {
    match flags {
        #[cfg(any(apple, target_os = "freebsd", target_os = "netbsd"))]
        c::NOTE_SECONDS => Some(Duration::from_secs(data)),
        #[cfg(any(apple, target_os = "freebsd", target_os = "netbsd"))]
        c::NOTE_USECONDS => Some(Duration::from_micros(data)),
        #[cfg(any(apple, target_os = "freebsd", target_os = "netbsd"))]
        c::NOTE_NSECONDS => Some(Duration::from_nanos(data)),
        0 => Some(Duration::from_millis(data)),
        _ => None,
    }
}

impl Event {
    /// Create a new `Event`.
    ///
    /// # Panics
    ///
    /// Panics if the filter is unknown or its timer interval does not fit
    /// the native event data field. See [`Self::try_new`] to handle errors.
    pub fn new(filter: EventFilter, flags: EventFlags, udata: *mut c::c_void) -> Event {
        Self::try_new(filter, flags, udata).expect("invalid kqueue event")
    }

    /// Create a new `Event`, returning `INVAL` for an unknown filter or
    /// `OVERFLOW` if a timer interval does not fit.
    #[allow(clippy::needless_update)]
    pub fn try_new(
        filter: EventFilter,
        flags: EventFlags,
        udata: *mut c::c_void,
    ) -> io::Result<Event> {
        let (ident, data, filter, fflags) = match filter {
            EventFilter::Read(fd) => (fd as uintptr_t, 0, c::EVFILT_READ, 0),
            EventFilter::Write(fd) => (fd as _, 0, c::EVFILT_WRITE, 0),
            #[cfg(target_os = "freebsd")]
            EventFilter::Empty(fd) => (fd as _, 0, c::EVFILT_EMPTY, 0),
            EventFilter::Vnode { vnode, flags } => (vnode as _, 0, c::EVFILT_VNODE, flags.bits()),
            EventFilter::Proc { pid, flags } => {
                (Pid::as_raw(Some(pid)) as _, 0, c::EVFILT_PROC, flags.bits())
            }
            EventFilter::Signal { signal, times: _ } => {
                (signal.as_raw() as _, 0, c::EVFILT_SIGNAL, 0)
            }
            EventFilter::Timer { ident, timer } => {
                #[cfg(any(apple, target_os = "freebsd"))]
                let (data, fflags) = exact_timer_value(timer);
                #[cfg(any(target_os = "dragonfly", target_os = "openbsd"))]
                let (data, fflags) = (timer.map_or(intptr_t::MAX as u128, |t| t.as_millis()), 0);
                #[cfg(target_os = "netbsd")]
                let (data, fflags) = if netbsd_has_timer_unit_flags() {
                    exact_timer_value(timer)
                } else {
                    // NetBSD before 10 uses milliseconds and rejects zero.
                    let millis = timer.map_or(intptr_t::MAX as u128, |t| {
                        (t.as_nanos() + 999_999) / 1_000_000
                    });
                    (millis, 0)
                };

                (ident as _, data, c::EVFILT_TIMER, fflags)
            }
            #[cfg(any(apple, freebsdlike))]
            EventFilter::User {
                ident,
                flags,
                user_flags,
            } => (ident as _, 0, c::EVFILT_USER, flags.bits() | user_flags.0),
            EventFilter::Unknown => return Err(io::Errno::INVAL),
        };

        Ok(Event {
            inner: kevent_t {
                ident,
                filter: filter as _,
                flags: flags.bits() as _,
                fflags,
                // OpenBSD and modern FreeBSD may have data wider than intptr_t.
                data: data.try_into().map_err(|_| io::Errno::OVERFLOW)?,
                udata: {
                    // On NetBSD, udata is an `isize` and not a pointer.
                    udata as _
                },
                ..unsafe { zeroed() }
            },
        })
    }

    /// Get the event flags for this event.
    pub fn flags(&self) -> EventFlags {
        EventFlags::from_bits_retain(self.inner.flags as _)
    }

    /// Get the user data for this event.
    pub fn udata(&self) -> *mut c::c_void {
        // On NetBSD, udata is an isize and not a pointer.
        self.inner.udata as _
    }

    /// Get the raw data for this event.
    pub fn data(&self) -> i64 {
        // On some BSDs, data is an `isize` and not an `i64`.
        self.inner.data as _
    }

    /// Get the filter of this event.
    ///
    /// The interval is not available from a returned timer event. Its
    /// `timer` field is always `None`; use [`Self::timer_expirations`]
    /// for the expiration count.
    pub fn filter(&self) -> EventFilter {
        self.filter_with_timer_interval(false)
    }

    /// Get the filter of an event created for registration with [`Self::new`]
    /// or [`Self::try_new`], including its encoded timer interval. Do not
    /// use this on events retrieved from the kernel.
    pub fn registration_filter(&self) -> EventFilter {
        self.filter_with_timer_interval(true)
    }

    /// Get the expiration count of a timer event retrieved from the kernel.
    /// Returns `None` for other filters or for error/receipt events.
    /// This is not meaningful on events created for registration.
    pub fn timer_expirations(&self) -> Option<u64> {
        if self.inner.filter == c::EVFILT_TIMER as _ && !self.flags().contains(EventFlags::ERROR) {
            u64::try_from(self.inner.data).ok()
        } else {
            None
        }
    }

    fn filter_with_timer_interval(&self, registration: bool) -> EventFilter {
        match self.inner.filter as _ {
            c::EVFILT_READ => EventFilter::Read(self.inner.ident as _),
            c::EVFILT_WRITE => EventFilter::Write(self.inner.ident as _),
            #[cfg(target_os = "freebsd")]
            c::EVFILT_EMPTY => EventFilter::Empty(self.inner.ident as _),
            c::EVFILT_VNODE => EventFilter::Vnode {
                vnode: self.inner.ident as _,
                flags: VnodeEvents::from_bits_retain(self.inner.fflags),
            },
            c::EVFILT_PROC => EventFilter::Proc {
                pid: Pid::from_raw(self.inner.ident as _).unwrap(),
                flags: ProcessEvents::from_bits_retain(self.inner.fflags),
            },
            c::EVFILT_SIGNAL => EventFilter::Signal {
                // SAFETY: `EventFilter::new` requires a valid `Signal`.
                signal: unsafe { Signal::from_raw_unchecked(self.inner.ident as _) },
                times: self.inner.data as _,
            },
            c::EVFILT_TIMER => EventFilter::Timer {
                ident: self.inner.ident as _,
                timer: if registration {
                    decode_timer_interval(self.inner.data as u64, self.inner.fflags)
                } else {
                    None
                },
            },
            #[cfg(any(apple, freebsdlike))]
            c::EVFILT_USER => EventFilter::User {
                ident: self.inner.ident as _,
                flags: UserFlags::from_bits_retain(self.inner.fflags),
                user_flags: UserDefinedFlags(self.inner.fflags & EVFILT_USER_FLAGS),
            },
            _ => EventFilter::Unknown,
        }
    }
}

/// Bottom 24 bits of a `u32`.
#[cfg(any(apple, freebsdlike))]
const EVFILT_USER_FLAGS: u32 = 0x00ff_ffff;

/// The possible filters for a `kqueue`.
#[repr(i16)]
#[non_exhaustive]
pub enum EventFilter {
    /// A read filter.
    Read(RawFd),

    /// A write filter.
    Write(RawFd),

    /// An empty filter.
    #[cfg(target_os = "freebsd")]
    Empty(RawFd),

    /// A VNode filter.
    Vnode {
        /// The file descriptor we looked for events in.
        vnode: RawFd,

        /// The flags for this event.
        flags: VnodeEvents,
    },

    /// A process filter.
    Proc {
        /// The process ID we waited on.
        pid: Pid,

        /// The flags for this event.
        flags: ProcessEvents,
    },

    /// A signal filter.
    Signal {
        /// The signal number we waited on.
        signal: Signal,

        /// The number of times the signal has been received since the last
        /// call to kevent.
        times: usize,
    },

    /// A timer filter.
    Timer {
        /// The identifier for this event.
        ident: intptr_t,

        /// The requested interval when registering a timer. OpenBSD and
        /// DragonFly BSD truncate fractional milliseconds (including positive
        /// durations below 1 ms). Before NetBSD 10, fractional milliseconds
        /// round up. These platforms use the native default millisecond unit.
        /// For retrieved events, use [`Event::timer_expirations`] instead.
        timer: Option<Duration>,
    },

    /// A user filter.
    #[cfg(any(apple, freebsdlike))]
    User {
        /// The identifier for this event.
        ident: intptr_t,

        /// The flags for this event.
        flags: UserFlags,

        /// The user-defined flags for this event.
        user_flags: UserDefinedFlags,
    },

    /// This filter is unknown.
    ///
    /// # Panics
    ///
    /// Passing this into `Event::new()` will result in a panic.
    Unknown,
}

bitflags::bitflags! {
    /// The flags for a `kqueue` event specifying actions to perform.
    #[repr(transparent)]
    #[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
    pub struct EventFlags: u16 {
        /// Add the event to the `kqueue`.
        const ADD = c::EV_ADD as _;

        /// Enable the event.
        const ENABLE = c::EV_ENABLE as _;

        /// Disable the event.
        const DISABLE = c::EV_DISABLE as _;

        /// Delete the event from the `kqueue`.
        const DELETE = c::EV_DELETE as _;

        /// TODO
        const RECEIPT = c::EV_RECEIPT as _;

        /// Clear the event after it is triggered.
        const ONESHOT = c::EV_ONESHOT as _;

        /// TODO
        const CLEAR = c::EV_CLEAR as _;

        /// TODO
        const EOF = c::EV_EOF as _;

        /// TODO
        const ERROR = c::EV_ERROR as _;

        /// <https://docs.rs/bitflags/*/bitflags/#externally-defined-flags>
        const _ = !0;
    }
}

bitflags::bitflags! {
    /// The flags for a virtual node event.
    #[repr(transparent)]
    #[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
    pub struct VnodeEvents: u32 {
        /// The file was deleted.
        const DELETE = c::NOTE_DELETE;

        /// The file was written to.
        const WRITE = c::NOTE_WRITE;

        /// The file was extended.
        const EXTEND = c::NOTE_EXTEND;

        /// The file had its attributes changed.
        const ATTRIBUTES = c::NOTE_ATTRIB;

        /// The file was renamed.
        const RENAME = c::NOTE_RENAME;

        /// Access to the file was revoked.
        const REVOKE = c::NOTE_REVOKE;

        /// The link count of the file has changed.
        const LINK = c::NOTE_LINK;

        /// <https://docs.rs/bitflags/*/bitflags/#externally-defined-flags>
        const _ = !0;
    }
}

bitflags::bitflags! {
    /// The flags for a process event.
    #[repr(transparent)]
    #[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
    pub struct ProcessEvents: u32 {
        /// The process exited.
        const EXIT = c::NOTE_EXIT;

        /// The process forked itself.
        const FORK = c::NOTE_FORK;

        /// The process executed a new process.
        const EXEC = c::NOTE_EXEC;

        /// Follow the process through `fork` calls (write only).
        const TRACK = c::NOTE_TRACK;

        /// An error has occurred with following the process.
        const TRACKERR = c::NOTE_TRACKERR;

        /// <https://docs.rs/bitflags/*/bitflags/#externally-defined-flags>
        const _ = !0;
    }
}

#[cfg(any(apple, freebsdlike))]
bitflags::bitflags! {
    /// The flags for a user event.
    #[repr(transparent)]
    #[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
    pub struct UserFlags: u32 {
        /// Ignore the user input flags.
        #[doc(alias = "NOP")]
        const NOINPUT = c::NOTE_FFNOP;

        /// Bitwise AND `fflags`.
        const AND = c::NOTE_FFAND;

        /// Bitwise OR `fflags`.
        const OR = c::NOTE_FFOR;

        /// Copy `fflags`.
        const COPY = c::NOTE_FFCOPY;

        /// Control mask for operations.
        const CTRLMASK = c::NOTE_FFCTRLMASK;

        /// User defined flags for masks.
        const UDFMASK = c::NOTE_FFLAGSMASK;

        /// Trigger the event.
        const TRIGGER = c::NOTE_TRIGGER;

        /// <https://docs.rs/bitflags/*/bitflags/#externally-defined-flags>
        const _ = !0;
    }
}

/// User-defined flags.
///
/// Only the lower 24 bits are used in this struct.
#[repr(transparent)]
#[cfg(any(apple, freebsdlike))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UserDefinedFlags(u32);

#[cfg(any(apple, freebsdlike))]
impl UserDefinedFlags {
    /// Create a new `UserDefinedFlags` from a `u32`.
    pub fn new(flags: u32) -> Self {
        Self(flags & EVFILT_USER_FLAGS)
    }

    /// Get the underlying `u32`.
    pub fn get(self) -> u32 {
        self.0
    }
}

/// `kqueue()`—Create a new `kqueue` file descriptor.
///
/// # References
///  - [Apple]
///  - [FreeBSD]
///  - [OpenBSD]
///  - [NetBSD]
///  - [DragonFly BSD]
///
/// [Apple]: https://developer.apple.com/library/archive/documentation/System/Conceptual/ManPages_iPhoneOS/man2/kqueue.2.html
/// [FreeBSD]: https://man.freebsd.org/cgi/man.cgi?query=kqueue&sektion=2
/// [OpenBSD]: https://man.openbsd.org/kqueue.2
/// [NetBSD]: https://man.netbsd.org/kqueue.2
/// [DragonFly BSD]: https://man.dragonflybsd.org/?command=kqueue&section=2
pub fn kqueue() -> io::Result<OwnedFd> {
    syscalls::kqueue()
}

/// `kevent(kqueue, changelist, eventlist, timeout)`—Wait for events on a
/// `kqueue`.
///
/// If an unsupported timeout is passed, this function fails with
/// [`io::Errno::INVAL`].
///
/// # Safety
///
/// The file descriptors referred to by the `Event` structs must be valid for
/// the lifetime of the `kqueue` file descriptor.
///
/// # References
///  - [Apple]
///  - [FreeBSD]
///  - [OpenBSD]
///  - [NetBSD]
///  - [DragonFly BSD]
///
/// [Apple]: https://developer.apple.com/library/archive/documentation/System/Conceptual/ManPages_iPhoneOS/man2/kevent.2.html
/// [FreeBSD]: https://man.freebsd.org/cgi/man.cgi?query=kevent&sektion=2
/// [OpenBSD]: https://man.openbsd.org/kevent.2
/// [NetBSD]: https://man.netbsd.org/kevent.2
/// [DragonFly BSD]: https://man.dragonflybsd.org/?command=kevent&section=2
pub unsafe fn kevent_timespec<Fd: AsFd, Buf: Buffer<Event>>(
    kqueue: Fd,
    changelist: &[Event],
    mut eventlist: Buf,
    timeout: Option<&Timespec>,
) -> io::Result<Buf::Output> {
    // Populate the event list with events.
    let len = syscalls::kevent(kqueue.as_fd(), changelist, eventlist.parts_mut(), timeout)
        .map(|res| res as _)?;

    Ok(eventlist.assume_init(len))
}

/// `kevent(kqueue, changelist, eventlist, timeout)`—Wait for events on a
/// `kqueue`.
///
/// This is a wrapper around [`kevent_timespec`] which takes a `Duration`
/// instead of a `Timespec` for the timemout value. `Timespec` has a signed
/// `i64` seconds field; if converting `Duration` to `Timespec` overflows,
/// `None` is passed as the timeout instead, such such a large timeout would
/// be effectively infinite in practice.
///
/// # Safety
///
/// The file descriptors referred to by the `Event` structs must be valid for
/// the lifetime of the `kqueue` file descriptor.
pub unsafe fn kevent<Fd: AsFd, Buf: Buffer<Event>>(
    kqueue: Fd,
    changelist: &[Event],
    eventlist: Buf,
    timeout: Option<Duration>,
) -> io::Result<Buf::Output> {
    let timeout = match timeout {
        Some(timeout) => match timeout.as_secs().try_into() {
            Ok(tv_sec) => Some(Timespec {
                tv_sec,
                tv_nsec: timeout.subsec_nanos() as _,
            }),
            Err(_) => None,
        },
        None => None,
    };

    kevent_timespec(kqueue, changelist, eventlist, timeout.as_ref())
}
