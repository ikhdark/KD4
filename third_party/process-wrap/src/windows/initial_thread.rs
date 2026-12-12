use std::{
	io::{Error, ErrorKind, Result},
	mem::size_of,
	os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
};

use windows::Win32::{
	Foundation::{ERROR_SUCCESS, FILETIME, HANDLE},
	System::{
		Diagnostics::ProcessSnapshotting::{
			HPSS, HPSSWALK, PSS_CAPTURE_THREADS, PSS_QUERY_THREAD_INFORMATION, PSS_THREAD_ENTRY,
			PSS_THREAD_INFORMATION, PSS_WALK_THREADS, PssCaptureSnapshot, PssFreeSnapshot,
			PssQuerySnapshot, PssWalkMarkerCreate, PssWalkMarkerFree, PssWalkSnapshot,
		},
		Threading::{
			GetCurrentProcess, GetProcessId, GetProcessIdOfThread, GetThreadTimes, OpenThread,
			ResumeThread, THREAD_QUERY_LIMITED_INFORMATION, THREAD_SUSPEND_RESUME,
		},
	},
};

fn check(status: u32) -> Result<()> {
	if status == ERROR_SUCCESS.0 {
		Ok(())
	} else {
		Err(Error::from_raw_os_error(status as i32))
	}
}

struct ThreadSnapshot(HPSS);

impl Drop for ThreadSnapshot {
	fn drop(&mut self) {
		// SAFETY: the snapshot was captured in the current process and is owned by self.
		unsafe { PssFreeSnapshot(GetCurrentProcess(), self.0) };
	}
}

struct WalkMarker(HPSSWALK);

impl Drop for WalkMarker {
	fn drop(&mut self) {
		// SAFETY: the marker is uniquely owned by self.
		unsafe { PssWalkMarkerFree(self.0) };
	}
}

/// Undo the temporary CREATE_SUSPENDED once, without altering other suspend counts.
/// Capture only the target's threads. If there is more than one, we cannot infer which is the
/// primary thread; custom spawners in that case must manage an explicit CREATE_SUSPENDED.
#[cfg_attr(feature = "tracing", tracing::instrument(level = "debug"))]
pub(crate) fn resume_initial_thread(child: HANDLE) -> Result<()> {
	// SAFETY: the caller keeps the child's process handle live throughout this call.
	let child_id = unsafe { GetProcessId(child) };
	if child_id == 0 {
		return Err(Error::last_os_error());
	}

	let mut snapshot = HPSS::default();
	// SAFETY: the live process handle is read, and snapshot is a writable output.
	check(unsafe { PssCaptureSnapshot(child, PSS_CAPTURE_THREADS, None, &mut snapshot) })?;
	let snapshot = ThreadSnapshot(snapshot);

	let mut count = PSS_THREAD_INFORMATION::default();
	// SAFETY: the class selects the exact structure and size supplied.
	check(unsafe {
		PssQuerySnapshot(
			snapshot.0,
			PSS_QUERY_THREAD_INFORMATION,
			(&mut count as *mut PSS_THREAD_INFORMATION).cast(),
			size_of::<PSS_THREAD_INFORMATION>() as u32,
		)
	})?;
	match count.ThreadsCaptured {
		1 => {}
		0 => return Err(Error::other("no threads belonging to the child were found")),
		_ => {
			return Err(Error::new(
				ErrorKind::Unsupported,
				"cannot identify the primary thread of a child with multiple threads",
			));
		}
	}

	let mut marker = HPSSWALK::default();
	// SAFETY: marker is a writable output and None selects the default allocator.
	check(unsafe { PssWalkMarkerCreate(None, &mut marker) })?;
	let marker = WalkMarker(marker);

	// Provide initialized bytes with the alignment and size of the native structure.
	#[repr(C)]
	union ThreadEntry {
		bytes: [u8; size_of::<PSS_THREAD_ENTRY>()],
		native: PSS_THREAD_ENTRY,
	}
	let mut entry = ThreadEntry {
		bytes: [0; size_of::<PSS_THREAD_ENTRY>()],
	};
	// SAFETY: bytes is initialized; the walk class writes a PSS_THREAD_ENTRY on success.
	let entry = unsafe {
		check(PssWalkSnapshot(
			snapshot.0,
			PSS_WALK_THREADS,
			marker.0,
			Some(&mut entry.bytes),
		))?;
		entry.native
	};
	if entry.ProcessId != child_id {
		return Err(Error::other(
			"the snapshot did not identify the child's initial thread",
		));
	}

	// SAFETY: OpenThread returns an owned handle on success; adoption closes it exactly once.
	let thread = unsafe {
		let thread = OpenThread(
			THREAD_SUSPEND_RESUME | THREAD_QUERY_LIMITED_INFORMATION,
			false,
			entry.ThreadId,
		)?;
		OwnedHandle::from_raw_handle(thread.0)
	};
	let raw_thread = HANDLE(thread.as_raw_handle());
	// SAFETY: the thread handle is still live.
	let owner_id = unsafe { GetProcessIdOfThread(raw_thread) };
	if owner_id == 0 {
		return Err(Error::last_os_error());
	}
	if owner_id != child_id {
		return Err(Error::other("the child's initial thread no longer exists"));
	}

	let [mut created, mut exited, mut kernel, mut user] = [FILETIME::default(); 4];
	// SAFETY: the live thread handle and the four writable output values are valid.
	unsafe {
		GetThreadTimes(
			raw_thread,
			&mut created,
			&mut exited,
			&mut kernel,
			&mut user,
		)
	}?;
	if created != entry.CreateTime {
		return Err(Error::other("the child's initial thread has changed"));
	}

	// SAFETY: the owned thread handle has suspend/resume rights and its identity is confirmed.
	match unsafe { ResumeThread(raw_thread) } {
		u32::MAX => Err(Error::last_os_error()),
		0 => Err(Error::other("the child's initial thread was not suspended")),
		// One decrement undoes only our own suspension, even if another remains.
		_ => Ok(()),
	}
}
