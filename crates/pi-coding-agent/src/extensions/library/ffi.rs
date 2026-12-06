#![allow(unsafe_code)]

use std::collections::HashMap;
use std::ffi::c_void;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use anyhow::{Context, Result, ensure};

use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

mod loader;
pub(super) mod tool;

use loader::Library;

const REQUEST: u32 = 0;
const NOTIFICATION: u32 = 1;
const RESULT: u32 = 2;
const ERROR: u32 = 3;
const CANCEL: u32 = 4;
const CLOSED: u32 = 5;
const TOOL_READY: u32 = 6;

#[repr(C)]
#[derive(Clone, Copy)]
struct Bytes {
    ptr: *const u8,
    len: usize,
}

impl Bytes {
    fn borrow(bytes: &[u8]) -> Self {
        Self { ptr: bytes.as_ptr(), len: bytes.len() }
    }

    unsafe fn read(&self) -> Option<&[u8]> {
        if self.len == 0 {
            Some(&[])
        } else if self.ptr.is_null() || self.len > isize::MAX as usize {
            None
        } else {
            // The plugin lends the buffer until this callback returns.
            Some(unsafe { std::slice::from_raw_parts(self.ptr, self.len) })
        }
    }
}

type Emit = extern "C" fn(usize, u32, u64, Bytes, Bytes) -> i32;
type Start = unsafe extern "C" fn(Bytes, Bytes, Emit, usize) -> u64;
type SendMessage = unsafe extern "C" fn(u64, u32, u64, Bytes, Bytes) -> i32;
type RegisterTools = unsafe extern "C" fn(u64, tool::RegisterTool, usize) -> i32;
type Close = unsafe extern "C" fn(u64) -> i32;

pub(super) enum Message {
    Request { id: u64, method: String, params: Value },
    Notification { method: String, params: Value },
    Response { id: u64, result: Result<Value, Value> },
    Tool { id: u64, api: tool::ToolApi, call_id: String, args: Value, update: pi_agent::ToolUpdateCallback },
    ToolReady(u64),
    Cancel(u64),
    Closed,
}

#[derive(Clone, Copy)]
struct Api {
    start: Start,
    send: SendMessage,
    register_tools: RegisterTools,
    close: Close,
}

static APIS: LazyLock<Mutex<HashMap<PathBuf, Api>>> = LazyLock::new(Mutex::default);

impl Api {
    fn load(path: &Path) -> Result<Self> {
        let path = path.canonicalize()?;
        let mut apis = crate::agent_session::lock(&APIS);
        if let Some(api) = apis.get(&path) {
            return Ok(*api);
        }
        let library = Library::open(&path).context("opening extension library")?;
        let start = unsafe { std::mem::transmute::<*mut c_void, Start>(library.symbol(c"pi_ext_start")?) };
        let send = unsafe { std::mem::transmute::<*mut c_void, SendMessage>(library.symbol(c"pi_ext_send")?) };
        let register_tools =
            unsafe { std::mem::transmute::<*mut c_void, RegisterTools>(library.symbol(c"pi_ext_register_tools")?) };
        let close = unsafe { std::mem::transmute::<*mut c_void, Close>(library.symbol(c"pi_ext_close")?) };
        let api = Self { start, send, register_tools, close };
        // Keep executable code mapped through process exit, including SDK runtime threads.
        std::mem::forget(library);
        apis.insert(path, api);
        Ok(api)
    }
}

pub(super) fn run_command(path: &Path, args: &[String]) -> Result<i32> {
    type Run = unsafe extern "C" fn(Bytes) -> i32;

    let path = path.canonicalize()?;
    let library = Library::open(&path).context("opening extension runner library")?;
    let run = unsafe { std::mem::transmute::<*mut c_void, Run>(library.symbol(c"pi_ext_run_command")?) };
    let path = path.to_str().context("extension library path is not UTF-8")?;
    let payload =
        serde_json::to_vec(&std::iter::once(path).chain(args.iter().map(String::as_str)).collect::<Vec<_>>())?;
    // The child process may still have threads executing library code when the runner returns.
    std::mem::forget(library);
    Ok(unsafe { run(Bytes::borrow(&payload)) })
}

type Callback = mpsc::UnboundedSender<Message>;

pub(super) struct Instance {
    id: u64,
    api: Api,
    callback: Option<Arc<Callback>>,
}

impl Instance {
    pub(super) fn start(path: &Path, agent_dir: &Path, cwd: &Path, callback: Callback) -> Result<Self> {
        let api = Api::load(path)?;
        let agent_dir = agent_dir.to_str().context("agent directory is not UTF-8")?;
        let cwd = cwd.to_str().context("working directory is not UTF-8")?;
        let callback = Arc::new(callback);
        let context = Arc::as_ptr(&callback).expose_provenance();
        let id =
            unsafe { (api.start)(Bytes::borrow(agent_dir.as_bytes()), Bytes::borrow(cwd.as_bytes()), emit, context) };
        ensure!(id != 0, "extension instance could not start");
        Ok(Self { id, api, callback: Some(callback) })
    }

    pub(super) async fn close(mut self) {
        if let Some(finished) = self.begin_close() {
            let _ = finished.await;
        }
    }

    fn begin_close(&mut self) -> Option<oneshot::Receiver<()>> {
        let callback = self.callback.take()?;
        let worker_callback = callback.clone();
        let close = self.api.close;
        let id = self.id;
        let (done, finished) = oneshot::channel();
        match std::thread::Builder::new().name("pi-extension-close".into()).spawn(move || {
            // The library stops callbacks before close returns.
            unsafe { close(id) };
            drop(worker_callback);
            let _ = done.send(());
        }) {
            Ok(_) => Some(finished),
            Err(error) => {
                // The plugin may still call back if the cleanup thread could not start.
                std::mem::forget(callback);
                let _ = writeln!(std::io::stderr(), "Could not start extension cleanup thread: {error}");
                None
            }
        }
    }

    pub(super) fn tools(&self) -> Result<HashMap<String, tool::ToolApi>> {
        let mut tools = HashMap::new();
        let context = std::ptr::from_mut(&mut tools).expose_provenance();
        let status = unsafe { (self.api.register_tools)(self.id, tool::register, context) };
        ensure!(status == 0, "extension could not register tools ({status})");
        Ok(tools)
    }

    pub(super) fn send(&self, message: Message) -> Result<()> {
        let status = match message {
            Message::Cancel(id) => unsafe {
                (self.api.send)(self.id, CANCEL, id, Bytes::borrow(&[]), Bytes::borrow(&[]))
            },
            message => {
                let (kind, id, method, value) = match message {
                    Message::Request { id, method, params } => (REQUEST, id, method, params),
                    Message::Notification { method, params } => (NOTIFICATION, 0, method, params),
                    Message::Response { id, result: Ok(value) } => (RESULT, id, String::new(), value),
                    Message::Response { id, result: Err(error) } => (ERROR, id, String::new(), error),
                    _ => anyhow::bail!("invalid outbound ABI message"),
                };
                let payload = serde_json::to_vec(&value)?;
                unsafe { (self.api.send)(self.id, kind, id, Bytes::borrow(method.as_bytes()), Bytes::borrow(&payload)) }
            }
        };
        ensure!(status == 0, "extension rejected the ABI call ({status})");
        Ok(())
    }
}

extern "C" fn emit(context: usize, kind: u32, id: u64, method: Bytes, payload: Bytes) -> i32 {
    let sent = std::panic::catch_unwind(|| {
        // The instance or cleanup thread owns the callback until close returns.
        let callback = unsafe { &*std::ptr::with_exposed_provenance::<Callback>(context) };
        let message = if kind == CLOSED {
            Message::Closed
        } else if kind == TOOL_READY {
            Message::ToolReady(id)
        } else {
            let value: Value = serde_json::from_slice(unsafe { payload.read() }?).ok()?;
            match kind {
                RESULT => Message::Response { id, result: Ok(value) },
                ERROR => Message::Response { id, result: Err(value) },
                REQUEST | NOTIFICATION => {
                    let method = std::str::from_utf8(unsafe { method.read() }?).ok()?.to_owned();
                    if kind == REQUEST {
                        Message::Request { id, method, params: value }
                    } else {
                        Message::Notification { method, params: value }
                    }
                }
                _ => return None,
            }
        };
        callback.send(message).ok()
    });
    if sent.ok().flatten().is_some() { 0 } else { -1 }
}

impl Drop for Instance {
    fn drop(&mut self) {
        let _ = self.begin_close();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc as sync;
    use std::time::Duration;

    use super::*;

    struct BlockedClose {
        context: usize,
        started: sync::SyncSender<()>,
        release: sync::Receiver<()>,
    }

    unsafe extern "C" fn close_after_release(id: u64) -> i32 {
        let close = unsafe { Box::from_raw(std::ptr::with_exposed_provenance_mut::<BlockedClose>(id as usize)) };
        if close.started.send(()).is_err() || close.release.recv_timeout(Duration::from_secs(5)).is_err() {
            return -1;
        }
        emit(close.context, CLOSED, 0, Bytes::borrow(&[]), Bytes::borrow(&[]))
    }

    unsafe extern "C" fn unused_start(_: Bytes, _: Bytes, _: Emit, _: usize) -> u64 {
        0
    }

    unsafe extern "C" fn unused_send(_: u64, _: u32, _: u64, _: Bytes, _: Bytes) -> i32 {
        -1
    }

    unsafe extern "C" fn unused_tools(_: u64, _: tool::RegisterTool, _: usize) -> i32 {
        -1
    }

    #[test]
    fn dropping_an_instance_does_not_block_tokio_or_end_the_callback_early() {
        let (callback, mut messages) = mpsc::unbounded_channel();
        let callback = Arc::new(callback);
        let weak_callback = Arc::downgrade(&callback);
        let (started, closing) = sync::sync_channel(1);
        let (release, resume) = sync::channel();
        let close =
            Box::new(BlockedClose { context: Arc::as_ptr(&callback).expose_provenance(), started, release: resume });
        let instance = Instance {
            id: Box::into_raw(close).expose_provenance() as u64,
            api: Api {
                start: unused_start,
                send: unused_send,
                register_tools: unused_tools,
                close: close_after_release,
            },
            callback: Some(callback),
        };

        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        runtime.block_on(async { drop(instance) });
        drop(runtime);

        closing.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(weak_callback.upgrade().is_some());
        release.send(()).unwrap();
        assert!(matches!(messages.blocking_recv(), Some(Message::Closed)));
        assert!(messages.blocking_recv().is_none());
    }
}
