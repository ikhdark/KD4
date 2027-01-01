// This file is copied from https://github.com/wezterm/wezterm (MIT license).
// Copyright (c) 2018-Present Wez Furlong
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
// The above copyright notice and this permission notice shall be included in
// all copies or substantial portions of the Software.
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.

use anyhow::Error;
use anyhow::ensure;
use std::io::Error as IoError;
use std::mem;
use std::ptr;
use std::ffi::c_void;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::System::Console::HPCON;
use windows_sys::Win32::System::Memory::LMEM_FIXED;
use windows_sys::Win32::System::Memory::LocalAlloc;
use windows_sys::Win32::System::Threading::DeleteProcThreadAttributeList;
use windows_sys::Win32::System::Threading::InitializeProcThreadAttributeList;
use windows_sys::Win32::System::Threading::LPPROC_THREAD_ATTRIBUTE_LIST;
use windows_sys::Win32::System::Threading::PROC_THREAD_ATTRIBUTE_JOB_LIST;
use windows_sys::Win32::System::Threading::PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE;
use windows_sys::Win32::System::Threading::UpdateProcThreadAttribute;

pub struct ProcThreadAttributeList {
    data: LPPROC_THREAD_ATTRIBUTE_LIST,
    job_list: Vec<HANDLE>,
}

impl ProcThreadAttributeList {
    pub fn with_capacity(num_attributes: u32) -> Result<Self, Error> {
        let mut bytes_required: usize = 0;
        // SAFETY: A null attribute-list pointer requests the required size; bytes_required is
        // writable usize storage for that output.
        unsafe {
            InitializeProcThreadAttributeList(
                ptr::null_mut(),
                num_attributes,
                0,
                &mut bytes_required,
            )
        };
        if bytes_required == 0 {
            return Err(IoError::last_os_error().into());
        }

        // SAFETY: LocalAlloc supplies Windows-native alignment for this opaque
        // object. No Rust reference or slice is formed over that storage.
        let data = unsafe { LocalAlloc(LMEM_FIXED, bytes_required) };
        if data.is_null() {
            return Err(IoError::last_os_error().into());
        }
        // SAFETY: data is aligned and covers the reported byte count.
        let res = unsafe {
            InitializeProcThreadAttributeList(data, num_attributes, 0, &mut bytes_required)
        };
        if res == 0 {
            let error = IoError::last_os_error();
            // SAFETY: initialization failed; only the allocator owns cleanup.
            unsafe { LocalFree(data) };
            return Err(error.into());
        }
        Ok(Self {
            data,
            job_list: Vec::new(),
        })
    }

    pub fn as_mut_ptr(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.data
    }

    pub fn set_pty(&mut self, con: HPCON) -> Result<(), Error> {
        // SAFETY: `con` is the Windows-defined value and size for this attribute.
        unsafe {
            self.update(
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE,
                con as *const c_void,
                mem::size_of::<HPCON>(),
            )
        }
    }

    pub fn set_job(&mut self, job: HANDLE) -> Result<(), Error> {
        ensure!(
            self.job_list.is_empty(),
            "job attribute has already been set"
        );
        // Atomic job attachment is intentionally required for native ConPTY
        // spawns. If Windows cannot honor the job list (for example, because a
        // parent job forbids nesting), fail the spawn rather than briefly run
        // an uncontained process tree.
        self.job_list = vec![job];
        let value = self.job_list.as_ptr().cast();
        let size = std::mem::size_of_val(self.job_list.as_slice());
        // SAFETY: `value` points to `self.job_list`, which remains alive while
        // the attribute list can reference it, and `size` covers that slice.
        unsafe { self.update(PROC_THREAD_ATTRIBUTE_JOB_LIST, value, size) }
    }

    unsafe fn update(
        &mut self,
        attribute: u32,
        value: *const c_void,
        size: usize,
    ) -> Result<(), Error> {
        // SAFETY: self owns the initialized attribute list; the caller supplies the attribute-
        // specific value and size and retains any referenced storage.
        let res = unsafe {
            UpdateProcThreadAttribute(
                self.as_mut_ptr(),
                0,
                attribute as usize,
                value,
                size,
                ptr::null_mut(),
                ptr::null(),
            )
        };
        ensure!(
            res != 0,
            "UpdateProcThreadAttribute failed: {}",
            IoError::last_os_error()
        );
        Ok(())
    }
}

impl Drop for ProcThreadAttributeList {
    fn drop(&mut self) {
        // SAFETY: Self is constructed only after successful initialization, and its backing
        // storage and job-list values remain alive during deletion.
        unsafe {
            DeleteProcThreadAttributeList(self.as_mut_ptr());
            LocalFree(self.data);
        }
    }
}

