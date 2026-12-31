//! Minimal ONNX Runtime C API binding, loaded at runtime from `onnxruntime.dll`.
//!
//! Only the ~14 entry points the ja→en MT model needs are used. `OrtApi` is a flat struct of
//! function pointers; indices below were generated from onnxruntime `v1.24.4`
//! `onnxruntime_c_api.h` (`struct OrtApi` member order, 415 members).
use std::ffi::{CStr, c_char, c_void};
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::core::{PCSTR, PCWSTR};

const IDX_GET_ERROR_MESSAGE: usize = 2;
const IDX_CREATE_ENV: usize = 3;
const IDX_CREATE_SESSION: usize = 7;
const IDX_RUN: usize = 9;
const IDX_CREATE_SESSION_OPTIONS: usize = 10;
const IDX_SET_GRAPH_OPT: usize = 23;
const IDX_SET_INTRA: usize = 24;
const IDX_CREATE_TENSOR_WITH_DATA: usize = 49;
const IDX_GET_TENSOR_DATA: usize = 51;
const IDX_GET_DIMS_COUNT: usize = 61;
const IDX_GET_DIMS: usize = 62;
const IDX_GET_TENSOR_TYPE_AND_SHAPE: usize = 65;
const IDX_CREATE_CPU_MEM: usize = 69;
const IDX_RELEASE_ENV: usize = 92;
const IDX_RELEASE_STATUS: usize = 93;
const IDX_RELEASE_MEM: usize = 94;
const IDX_RELEASE_SESSION: usize = 95;
const IDX_RELEASE_VALUE: usize = 96;
const IDX_RELEASE_INFO: usize = 99;
const IDX_RELEASE_SESSION_OPTIONS: usize = 100;

pub const DT_FLOAT: i32 = 1;
pub const DT_INT64: i32 = 7;
const ORT_LOGGING_LEVEL_WARNING: i32 = 2;
const ORT_ENABLE_ALL: i32 = 99;
const ORT_ARENA_ALLOCATOR: i32 = 1;
const ORT_MEMTYPE_DEFAULT: i32 = 0;

#[repr(C)]
struct OrtApiBase {
    get_api: unsafe extern "system" fn(u32) -> *const c_void,
    get_version: unsafe extern "system" fn() -> *const c_char,
}

type FCreateEnv =
    unsafe extern "system" fn(i32, *const c_char, *mut *mut c_void) -> *mut c_void;
type FSessionOptions = unsafe extern "system" fn(*mut *mut c_void) -> *mut c_void;
type FSetInt = unsafe extern "system" fn(*mut c_void, i32) -> *mut c_void;
type FCreateSession = unsafe extern "system" fn(
    *mut c_void,
    *const u16,
    *mut c_void,
    *mut *mut c_void,
) -> *mut c_void;
type FCreateCpuMem =
    unsafe extern "system" fn(i32, i32, *mut *mut c_void) -> *mut c_void;
type FCreateTensor = unsafe extern "system" fn(
    *mut c_void,
    *mut c_void,
    usize,
    *const i64,
    usize,
    i32,
    *mut *mut c_void,
) -> *mut c_void;
type FRun = unsafe extern "system" fn(
    *mut c_void,
    *mut c_void,
    *const *const c_char,
    *const *const c_void,
    usize,
    *const *const c_char,
    usize,
    *mut *mut c_void,
) -> *mut c_void;
type FTensorShape =
    unsafe extern "system" fn(*const c_void, *mut *mut c_void) -> *mut c_void;
type FDimsCount = unsafe extern "system" fn(*const c_void, *mut usize) -> *mut c_void;
type FDims = unsafe extern "system" fn(*const c_void, *mut i64, usize) -> *mut c_void;
type FTensorData = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> *mut c_void;
type FRelease = unsafe extern "system" fn(*mut c_void);
type FErrMsg = unsafe extern "system" fn(*const c_void) -> *const c_char;

pub struct Ort {
    api: *const c_void,
    pub env: *mut c_void,
    pub mem: *mut c_void,
}

unsafe impl Send for Ort {}
unsafe impl Sync for Ort {}

impl Ort {
    /// Load `onnxruntime.dll` from `dll` and create an environment + CPU memory info.
    pub fn load(dll: &Path) -> Result<Ort, String> {
        let wide: Vec<u16> = dll.as_os_str().encode_wide().chain(Some(0)).collect();
        let h = unsafe { LoadLibraryW(PCWSTR::from_raw(wide.as_ptr())) }
            .map_err(|e| format!("load {}: {e}", dll.display()))?;
        let proc = unsafe { GetProcAddress(h, PCSTR::from_raw(c"OrtGetApiBase".as_ptr() as *const u8)) }
            .ok_or("OrtGetApiBase missing")?;
        let get_base: unsafe extern "system" fn() -> *const OrtApiBase =
            unsafe { std::mem::transmute(proc) };
        let base = unsafe { get_base() };
        let api = unsafe { ((*base).get_api)(24) };
        if api.is_null() {
            return Err("ORT GetApi(24) returned null".into());
        }
        let mut ort = Ort { api, env: std::ptr::null_mut(), mem: std::ptr::null_mut() };
        // CreateEnv
        let f: FCreateEnv = unsafe { ort.func(IDX_CREATE_ENV) };
        let mut env = std::ptr::null_mut();
        let st = unsafe { f(ORT_LOGGING_LEVEL_WARNING, c"j2e".as_ptr(), &mut env) };
        unsafe { ort.check(st)? };
        // CreateCpuMemoryInfo
        let f: FCreateCpuMem = unsafe { ort.func(IDX_CREATE_CPU_MEM) };
        let mut mem = std::ptr::null_mut();
        let st = unsafe { f(ORT_ARENA_ALLOCATOR, ORT_MEMTYPE_DEFAULT, &mut mem) };
        unsafe { ort.check(st)? };
        ort.env = env;
        ort.mem = mem;
        let _ = h;
        Ok(ort)
    }

    unsafe fn func<T: Copy>(&self, idx: usize) -> T {
        let p = unsafe { *(self.api as *const *const c_void).add(idx) };
        unsafe { std::mem::transmute_copy(&p) }
    }

    unsafe fn check(&self, st: *mut c_void) -> Result<(), String> {
        if st.is_null() {
            return Ok(());
        }
        let f: FErrMsg = unsafe { self.func(IDX_GET_ERROR_MESSAGE) };
        let msg = unsafe { CStr::from_ptr(f(st)) }.to_string_lossy().into_owned();
        let rel: FRelease = unsafe { self.func(IDX_RELEASE_STATUS) };
        unsafe { rel(st) };
        Err(msg)
    }

    /// Create a session on `path` with `threads` intra-op threads and all graph optimisations.
    pub fn session(&self, path: &Path, threads: i32) -> Result<*mut c_void, String> {
        let mut opts = std::ptr::null_mut();
        let f: FSessionOptions = unsafe { self.func(IDX_CREATE_SESSION_OPTIONS) };
        unsafe { self.check(f(&mut opts))? };
        let f: FSetInt = unsafe { self.func(IDX_SET_INTRA) };
        unsafe { self.check(f(opts, threads))? };
        let f: FSetInt = unsafe { self.func(IDX_SET_GRAPH_OPT) };
        unsafe { self.check(f(opts, ORT_ENABLE_ALL))? };
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut sess = std::ptr::null_mut();
        let f: FCreateSession = unsafe { self.func(IDX_CREATE_SESSION) };
        let r = unsafe { self.check(f(self.env, wide.as_ptr(), opts, &mut sess)) };
        let rel: FRelease = unsafe { self.func(IDX_RELEASE_SESSION_OPTIONS) };
        unsafe { rel(opts) };
        r?;
        Ok(sess)
    }

    pub fn release_session(&self, s: *mut c_void) {
        let f: FRelease = unsafe { self.func(IDX_RELEASE_SESSION) };
        unsafe { f(s) };
    }

    /// Run `session` with named inputs (already built `OrtValue`s) and named outputs.
    pub unsafe fn run(
        &self,
        sess: *mut c_void,
        ins: &[(*const c_char, *mut c_void)],
        outs: &[*const c_char],
    ) -> Result<Vec<OrtValue>, String> {
        let names_in: Vec<*const c_char> = ins.iter().map(|x| x.0).collect();
        let vals_in: Vec<*const c_void> = ins.iter().map(|x| x.1 as *const c_void).collect();
        let mut vals_out: Vec<*mut c_void> = vec![std::ptr::null_mut(); outs.len()];
        let f: FRun = unsafe { self.func(IDX_RUN) };
        let st = unsafe {
            f(
                sess,
                std::ptr::null_mut(),
                names_in.as_ptr(),
                vals_in.as_ptr(),
                ins.len(),
                outs.as_ptr(),
                outs.len(),
                vals_out.as_mut_ptr(),
            )
        };
        unsafe { self.check(st)? };
        Ok(vals_out.into_iter().map(|p| OrtValue { ptr: p }).collect())
    }

    /// Wrap a borrowed buffer as an ORT tensor (no copy; the buffer must outlive the value).
    pub unsafe fn tensor<T>(
        &self,
        data: *mut T,
        data_len_bytes: usize,
        dims: &[i64],
        dtype: i32,
    ) -> Result<OrtValue, String> {
        let f: FCreateTensor = unsafe { self.func(IDX_CREATE_TENSOR_WITH_DATA) };
        let mut out = std::ptr::null_mut();
        let st = unsafe {
            f(
                self.mem,
                data as *mut c_void,
                data_len_bytes,
                dims.as_ptr(),
                dims.len(),
                dtype,
                &mut out,
            )
        };
        unsafe { self.check(st)? };
        Ok(OrtValue { ptr: out })
    }
}

impl Drop for Ort {
    fn drop(&mut self) {
        unsafe {
            if !self.mem.is_null() {
                let f: FRelease = self.func(IDX_RELEASE_MEM);
                f(self.mem);
            }
            if !self.env.is_null() {
                let f: FRelease = self.func(IDX_RELEASE_ENV);
                f(self.env);
            }
        }
    }
}

/// Owned `OrtValue` (released on drop).
pub struct OrtValue {
    ptr: *mut c_void,
}

impl OrtValue {
    pub fn as_ptr(&self) -> *mut c_void {
        self.ptr
    }
}

/// Typed accessors that need the api pointer (free functions so `OrtValue` stays api-agnostic).
impl Ort {
    pub unsafe fn value_f32(&self, v: &OrtValue) -> Result<(Vec<f32>, Vec<i64>), String> {
        let (ptr, len) = unsafe { self.value_bytes(v)? };
        let mut out = vec![0f32; len / 4];
        unsafe { std::ptr::copy_nonoverlapping(ptr as *const f32, out.as_mut_ptr(), out.len()) };
        let dims = unsafe { self.dims(v)? };
        Ok((out, dims))
    }

    pub unsafe fn value_bytes(&self, v: &OrtValue) -> Result<(*const u8, usize), String> {
        let f: FTensorData = unsafe { self.func(IDX_GET_TENSOR_DATA) };
        let mut data = std::ptr::null_mut();
        let st = unsafe { f(v.ptr, &mut data) };
        unsafe { self.check(st)? };
        let dims = unsafe { self.dims(v)? };
        let n: usize = dims.iter().map(|&d| d.max(0) as usize).product();
        Ok((data as *const u8, n * 4))
    }

    pub unsafe fn dims(&self, v: &OrtValue) -> Result<Vec<i64>, String> {
        let f: FTensorShape = unsafe { self.func(IDX_GET_TENSOR_TYPE_AND_SHAPE) };
        let mut info = std::ptr::null_mut();
        let st = unsafe { f(v.ptr, &mut info) };
        unsafe { self.check(st)? };
        let fc: FDimsCount = unsafe { self.func(IDX_GET_DIMS_COUNT) };
        let mut n: usize = 0;
        let st = unsafe { fc(info, &mut n) };
        let r = unsafe { self.check(st) };
        if let Err(e) = r {
            let rel: FRelease = unsafe { self.func(IDX_RELEASE_INFO) };
            unsafe { rel(info) };
            return Err(e);
        }
        let mut dims = vec![0i64; n];
        let fd: FDims = unsafe { self.func(IDX_GET_DIMS) };
        let st = unsafe { fd(info, dims.as_mut_ptr(), n) };
        let r = unsafe { self.check(st) };
        let rel: FRelease = unsafe { self.func(IDX_RELEASE_INFO) };
        unsafe { rel(info) };
        r?;
        Ok(dims)
    }

}

impl Ort {
    /// Release an `OrtValue` (all values are freed explicitly through the api pointer).
    pub fn free(&self, v: OrtValue) {
        if !v.ptr.is_null() {
            let f: FRelease = unsafe { self.func(IDX_RELEASE_VALUE) };
            unsafe { f(v.ptr) };
        }
        std::mem::forget(v);
    }
}
