use std::collections::HashMap;

use anyhow::{Result, bail, ensure};
use serde_json::Value;

use super::Bytes;

#[repr(C)]
#[derive(Clone, Copy)]
struct ToolKey {
    instance: u64,
    index: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct StepHandle {
    instance: u64,
    id: u64,
}

#[repr(C)]
struct PollResult {
    status: u32,
    payload: Bytes,
}

type FreeBytes = extern "C" fn(Bytes);

#[repr(C)]
#[derive(Clone, Copy)]
pub(in crate::extensions::library) struct ToolApi {
    key: ToolKey,
    execute: unsafe extern "C" fn(ToolKey, Bytes, Bytes, FreeBytes) -> StepHandle,
    poll: unsafe extern "C" fn(StepHandle) -> PollResult,
    cancel: unsafe extern "C" fn(StepHandle),
    destroy: unsafe extern "C" fn(StepHandle),
    set_waker: unsafe extern "C" fn(StepHandle, u64) -> i32,
    free_result: FreeBytes,
}

pub(super) type RegisterTool = extern "C" fn(usize, Bytes, ToolApi) -> i32;

pub(super) extern "C" fn register(context: usize, name: Bytes, api: ToolApi) -> i32 {
    let result = std::panic::catch_unwind(|| {
        let name = std::str::from_utf8(unsafe { name.read() }?).ok()?;
        let tools = unsafe { &mut *std::ptr::with_exposed_provenance_mut::<HashMap<String, ToolApi>>(context) };
        tools.entry(name.to_owned()).or_insert(api);
        Some(())
    });
    if result.ok().flatten().is_some() { 0 } else { -1 }
}

pub(in crate::extensions::library) struct Drive {
    api: ToolApi,
    step: StepHandle,
    terminal: bool,
}

impl Drive {
    pub(in crate::extensions::library) fn start(api: ToolApi, call_id: &str, args: Value, token: u64) -> Result<Self> {
        let args = serde_json::to_vec(&args)?.into_boxed_slice();
        let len = args.len();
        let ptr = Box::into_raw(args).cast::<u8>();
        let step = unsafe { (api.execute)(api.key, Bytes::borrow(call_id.as_bytes()), Bytes { ptr, len }, free_args) };
        ensure!(step.id != 0, "extension tool rejected the call");
        let drive = Self { api, step, terminal: false };
        ensure!(unsafe { (api.set_waker)(step, token) } == 0, "could not subscribe to extension tool completion");
        Ok(drive)
    }

    pub(in crate::extensions::library) fn poll(&mut self) -> Result<Option<Result<Value, Value>>> {
        let result = unsafe { (self.api.poll)(self.step) };
        let payload = OwnedResult(result.payload, self.api.free_result);
        match result.status {
            0 => Ok(None),
            1 | 2 => {
                self.terminal = true;
                let bytes = unsafe { payload.0.read() }.ok_or_else(|| anyhow::anyhow!("invalid tool result buffer"))?;
                let value = serde_json::from_slice(bytes)?;
                Ok(Some(if result.status == 1 { Ok(value) } else { Err(value) }))
            }
            status => bail!("unknown extension tool poll status {status}"),
        }
    }
}

impl Drop for Drive {
    fn drop(&mut self) {
        unsafe {
            if !self.terminal {
                (self.api.cancel)(self.step);
            }
            (self.api.destroy)(self.step);
        }
    }
}

struct OwnedResult(Bytes, FreeBytes);

impl Drop for OwnedResult {
    fn drop(&mut self) {
        if !self.0.ptr.is_null() {
            (self.1)(self.0);
        }
    }
}

extern "C" fn free_args(args: Bytes) {
    // execute receives ownership of the allocation without changing its length.
    drop(unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(args.ptr.cast_mut(), args.len)) });
}
