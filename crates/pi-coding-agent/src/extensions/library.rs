mod ffi;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use pi_agent::{AgentTool, AgentToolResult, SharedTool, ToolExecutionMode, ToolUpdateCallback};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use self::ffi::Message;
use self::ffi::tool::{Drive, ToolApi};
use super::loader::LoadEntry;
use super::registry::{Registry, ToolDescriptor};
use super::runner::ExtensionRunner;
use crate::agent_session::lock;
use crate::extension_ui::ExtensionUi;

use super::component::{CustomRequest, CustomView};

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, Value>>>>>;

struct Peer {
    outgoing: mpsc::UnboundedSender<Message>,
    pending: Pending,
    closed: CancellationToken,
    finished: CancellationToken,
    id: AtomicU64,
}

impl Drop for Peer {
    fn drop(&mut self) {
        self.closed.cancel();
    }
}

struct RequestGuard<'a> {
    peer: &'a Peer,
    id: u64,
}

impl Drop for RequestGuard<'_> {
    fn drop(&mut self) {
        if lock(&self.peer.pending).remove(&self.id).is_some() {
            let _ = self.peer.outgoing.send(Message::Cancel(self.id));
        }
    }
}

impl Peer {
    async fn request(&self, method: &str, params: Value, cancel: CancellationToken) -> Result<Value> {
        self.call(cancel, |id| Message::Request { id, method: method.into(), params }).await
    }

    async fn call(&self, cancel: CancellationToken, message: impl FnOnce(u64) -> Message) -> Result<Value> {
        let id = self.id.fetch_add(1, Ordering::Relaxed);
        let (reply, receive) = oneshot::channel();
        lock(&self.pending).insert(id, reply);
        let _guard = RequestGuard { peer: self, id };
        self.outgoing.send(message(id))?;
        let result = tokio::select! {
            _ = cancel.cancelled() => bail!("extension request cancelled"),
            _ = self.closed.cancelled() => bail!("extension connection closed"),
            response = receive => response?,
        };
        result.map_err(|error| anyhow::anyhow!("{}", error["message"].as_str().unwrap_or("extension request failed")))
    }
}

#[derive(Default)]
struct HostState {
    widgets: HashMap<String, Arc<dyn ExtensionUi>>,
    panels: HashMap<String, Panel>,
}

struct Panel {
    lines: Arc<Mutex<Vec<String>>>,
    done: oneshot::Sender<Value>,
}

struct PanelView {
    surface: String,
    width: Option<usize>,
    lines: Arc<Mutex<Vec<String>>>,
    outgoing: mpsc::UnboundedSender<Message>,
}

impl pi_tui::Component for PanelView {
    fn render(&mut self, width: usize) -> Vec<String> {
        if self.width.replace(width) != Some(width) {
            let _ = self.outgoing.send(Message::Notification {
                method: "ui.resize".into(),
                params: json!({"surface":self.surface,"width":width}),
            });
        }
        lock(&self.lines).iter().map(|line| pi_tui::utils::truncate_to_width(line, width)).collect()
    }

    fn handles_input(&self) -> bool {
        true
    }

    fn handle_input(&mut self, data: &str) {
        let _ = self.outgoing.send(Message::Notification {
            method: "ui.key".into(),
            params: json!({"surface":self.surface,"data":data,"key":pi_tui::parse_key(data)}),
        });
    }
}

fn host_request(
    runner: &ExtensionRunner,
    path: &str,
    state: &mut HostState,
    method: &str,
    params: &Value,
) -> Result<Value> {
    let text = |key: &str| params[key].as_str().unwrap_or_default();
    let args = |values: Vec<Value>| super::ops::Args(values.into_iter().map(Into::into).collect());
    let result = match method {
        "session.getBranch" => {
            let session = runner.session().context("session is not bound")?;
            super::ops_session::read_manager(
                &session.session_manager(),
                "getBranch",
                &args(vec![Value::Null, Value::Null, params["fromId"].clone()]),
            )
        }
        "session.appendEntry" => {
            let session = runner.session().context("session is not bound")?;
            session.append_custom_entry(text("customType"), params.get("data").cloned());
            Ok(Value::Null)
        }
        "ui.setWidget" => {
            let key = text("key");
            if params["lines"].is_null() {
                state.widgets.remove(key);
            } else {
                state.widgets.insert(key.to_owned(), runner.bindings().ui);
            }
            super::ops_ui::sync(
                runner,
                "setWidget",
                &args(vec![json!(0), json!(key), params["lines"].clone(), params["placement"].clone()]),
            )
            .map(pi_js::HostValue::into_json)
        }
        "ui.notify" => super::ops_ui::sync(
            runner,
            "notify",
            &args(vec![json!(0), params["message"].clone(), params["type"].clone(), json!(path)]),
        )
        .map(pi_js::HostValue::into_json),
        "ui.update" => {
            let panel = state.panels.get(text("surface")).context("unknown panel surface")?;
            *lock(&panel.lines) = serde_json::from_value(params["lines"].clone())?;
            runner.bindings().ui.request_render(false);
            Ok(Value::Null)
        }
        "ui.close" => {
            if let Some(panel) = state.panels.remove(text("surface")) {
                let _ = panel.done.send(params["result"].clone());
            }
            Ok(Value::Null)
        }
        method => bail!("unsupported native host method {method}"),
    };
    result.map_err(|error| anyhow::anyhow!(error.message))
}

pub(super) struct Plugin {
    peer: Arc<Peer>,
    tools: HashMap<String, ToolApi>,
    pub(super) registry: Registry,
    pub(super) path: String,
}

/// Runs a library's optional command entry point in a separate Pi process.
pub fn run_extension_command(args: &[String]) -> Option<Result<i32>> {
    if args.first().is_none_or(|arg| arg != "--extension-runner") {
        return None;
    }
    Some(
        args.get(1)
            .context("missing extension runner library")
            .and_then(|path| ffi::run_command(Path::new(path), &args[2..])),
    )
}

impl Plugin {
    pub(super) async fn load(runner: &ExtensionRunner, entry: &LoadEntry) -> Result<Self> {
        ensure!(
            entry.is_explicit_library(),
            "name the library in package.json pi.extensions or pass it with --extension"
        );
        let (callback, incoming) = mpsc::unbounded_channel();
        let (started, startup) = oneshot::channel();
        let (path, agent_dir, cwd) =
            (entry.resolved_path.clone(), runner.agent_dir().to_owned(), runner.cwd().to_owned());
        std::thread::Builder::new()
            .name("pi-extension-load".into())
            .spawn(move || {
                let loaded = ffi::Instance::start(&path, &agent_dir, &cwd, callback).and_then(|instance| {
                    let tools = instance.tools()?;
                    Ok((instance, tools))
                });
                let _ = started.send(loaded);
            })
            .context("could not start extension loading thread")?;
        let (instance, registered_tools) = tokio::time::timeout(Duration::from_secs(10), startup)
            .await
            .context("extension startup timed out")?
            .context("extension loading thread exited")??;
        let (outgoing, outgoing_rx) = mpsc::unbounded_channel();
        let peer = Arc::new(Peer {
            outgoing,
            pending: Arc::default(),
            closed: CancellationToken::new(),
            finished: CancellationToken::new(),
            id: AtomicU64::new(1),
        });
        let driver = Driver {
            runner: runner.weak(),
            path: entry.path.clone(),
            closed: peer.closed.clone(),
            pending: peer.pending.clone(),
            outgoing: peer.outgoing.clone(),
            state: HostState::default(),
            running_tools: HashMap::new(),
        };
        let finished = peer.finished.clone();
        tokio::spawn(async move {
            driver.run(&instance, incoming, outgoing_rx).await;
            instance.close().await;
            finished.cancel();
        });
        let mode = runner.load_mode().unwrap_or_else(|| runner.mode());
        let platform = match std::env::consts::OS {
            "macos" => "darwin",
            "windows" => "win32",
            other => other,
        };
        let extension_runner = std::env::var_os("PI_BIN")
            .map(PathBuf::from)
            .or_else(|| std::env::current_exe().ok())
            .and_then(|program| Some(json!({"program": program.to_str()?, "library": entry.resolved_path.to_str()?})));
        let init = json!({
            "protocolVersion":1, "piVersion":env!("CARGO_PKG_VERSION"), "cwd": runner.cwd(), "agentDir":runner.agent_dir(),
            "extensionPath":entry.path, "platform":platform,
            "mode":mode.as_str(), "hasUI":mode.has_ui(), "flags":{},
            "features":["toolRenderers","render.spinner","render.refresh","ui.getTheme","theme_changed","ui.working",
                "ui.chatStyle","contextEntries","toolResultExpander","providerAuth","contextEvents","compactionInstructions"],
            "extensionRunner":extension_runner
        });
        let result =
            tokio::time::timeout(Duration::from_secs(10), peer.request("initialize", init, CancellationToken::new()))
                .await??;
        ensure!(result["protocolVersion"] == 1, "extension protocol version must be 1");
        let source_info = entry.to_json()["sourceInfo"].clone();
        let mut tools: Vec<ToolDescriptor> = serde_json::from_value(result.get("tools").cloned().unwrap_or(json!([])))?;
        for tool in &mut tools {
            ensure!(registered_tools.contains_key(&tool.name), "missing C ABI registration for tool {}", tool.name);
            tool.extension_path = entry.path.clone();
            tool.source_info = source_info.clone();
            if tool.label.is_empty() {
                tool.label.clone_from(&tool.name);
            }
        }
        runner
            .call_json("loadLibrary", vec![entry.to_json(), result])
            .await
            .map_err(|error| anyhow::anyhow!(error.display_with_stack()))?;
        let _ = peer.outgoing.send(Message::Notification { method: "initialized".into(), params: json!({}) });
        let registry = Registry { tools, ..Registry::default() };
        Ok(Self { peer, tools: registered_tools, registry, path: entry.path.clone() })
    }

    pub(super) fn tools(&self) -> Vec<SharedTool> {
        self.registry
            .tools
            .iter()
            .map(|spec| {
                Arc::new(LibraryTool {
                    peer: Arc::downgrade(&self.peer),
                    spec: spec.clone(),
                    api: self.tools[&spec.name],
                }) as SharedTool
            })
            .collect()
    }

    pub(super) async fn call(&self, method: &str, params: Value) -> Result<Value> {
        self.peer.request(method, params, CancellationToken::new()).await
    }
}

struct Driver {
    runner: Weak<ExtensionRunner>,
    path: String,
    closed: CancellationToken,
    pending: Pending,
    outgoing: mpsc::UnboundedSender<Message>,
    state: HostState,
    running_tools: HashMap<u64, RunningTool>,
}

struct RunningTool {
    drive: Drive,
    call_id: String,
    update: ToolUpdateCallback,
}

impl Driver {
    async fn run(
        mut self,
        instance: &ffi::Instance,
        mut incoming: mpsc::UnboundedReceiver<Message>,
        mut outgoing: mpsc::UnboundedReceiver<Message>,
    ) {
        loop {
            tokio::select! {
                _ = self.closed.cancelled() => break,
                message = incoming.recv() => match message {
                    None | Some(Message::Closed) => break,
                    Some(message) => self.on_message(message),
                },
                message = outgoing.recv() => {
                    let Some(message) = message else { break };
                    if let Err(error) = self.send(instance, message) {
                        if let Some(runner) = self.runner.upgrade() {
                            runner.emit_error(super::runner::ExtensionError {
                                extension_path: self.path.clone(), event: "abi".into(),
                                error: error.to_string(), stack: None,
                            });
                        }
                        break;
                    }
                }
            }
        }
        self.closed.cancel();
        self.running_tools.clear();
        for (key, ui) in self.state.widgets.drain() {
            ui.set_widget(&key, None, None);
        }
    }

    fn send(&mut self, instance: &ffi::Instance, message: Message) -> Result<()> {
        match message {
            Message::Tool { id, api, call_id, args, update } => {
                if !lock(&self.pending).contains_key(&id) {
                    return Ok(());
                }
                match Drive::start(api, &call_id, args, id) {
                    Ok(drive) => {
                        self.running_tools.insert(id, RunningTool { drive, call_id, update });
                    }
                    Err(error) => self.complete(id, Err(json!({"message": error.to_string()}))),
                }
                Ok(())
            }
            Message::Cancel(id) if self.running_tools.remove(&id).is_some() => Ok(()),
            message => instance.send(message),
        }
    }

    fn complete(&self, id: u64, result: Result<Value, Value>) {
        if let Some(reply) = lock(&self.pending).remove(&id) {
            let _ = reply.send(result);
        }
    }

    fn poll_tool(&mut self, id: u64) {
        let Some(mut tool) = self.running_tools.remove(&id) else { return };
        match tool.drive.poll() {
            Ok(None) => {
                self.running_tools.insert(id, tool);
            }
            Ok(Some(result)) => self.complete(id, result),
            Err(error) => self.complete(id, Err(json!({"message": error.to_string()}))),
        }
    }

    fn on_message(&mut self, message: Message) {
        let (id, method, params) = match message {
            Message::Request { id, method, params } => (Some(id), method, params),
            Message::Notification { method, params } => (None, method, params),
            Message::Response { id, result } => {
                self.complete(id, result);
                return;
            }
            Message::ToolReady(id) => {
                self.poll_tool(id);
                return;
            }
            _ => return,
        };
        let result = match method.as_str() {
            "tool.update" => {
                if let Some(call_id) = params["toolCallId"].as_str()
                    && let Some(tool) = self.running_tools.values().find(|tool| tool.call_id == call_id)
                    && let Ok(update) = serde_json::from_value(params["partial"].clone())
                {
                    (tool.update)(update);
                }
                Ok(Value::Null)
            }
            "ui.custom" => {
                let Some(id) = id else { return };
                match self.open_panel(id, &params) {
                    Ok(()) => return,
                    Err(error) => Err(error),
                }
            }
            "session.getBranch" | "session.appendEntry" | "ui.setWidget" | "ui.notify" | "ui.update" | "ui.close" => {
                self.runner
                    .upgrade()
                    .context("extension host closed")
                    .and_then(|runner| host_request(&runner, &self.path, &mut self.state, &method, &params))
            }
            _ => {
                let runner = self.runner.clone();
                let path = self.path.clone();
                let outgoing = self.outgoing.clone();
                tokio::spawn(async move {
                    let Some(runner) = runner.upgrade() else { return };
                    let result = runner
                        .call_json("libraryHostCall", vec![json!(path), json!(method), params])
                        .await
                        .map_err(|error| anyhow::anyhow!(error.message));
                    if let Some(id) = id {
                        respond(&outgoing, id, result);
                    }
                });
                return;
            }
        };
        if let Some(id) = id {
            respond(&self.outgoing, id, result);
        }
    }

    fn open_panel(&mut self, id: u64, params: &Value) -> Result<()> {
        let runner = self.runner.upgrade().context("extension host closed")?;
        ensure!(runner.mode().has_ui(), "pi has no UI in this mode");
        let surface =
            params["surface"].as_str().filter(|surface| !surface.is_empty()).context("missing panel surface")?;
        ensure!(!self.state.panels.contains_key(surface), "panel surface is already open");
        let lines = Arc::new(Mutex::new(serde_json::from_value(params["lines"].clone())?));
        let (sender, done) = oneshot::channel();
        let request = CustomRequest {
            view: CustomView::Native {
                id: runner.next_id(),
                component: Box::new(PanelView {
                    surface: surface.into(),
                    width: None,
                    lines: lines.clone(),
                    outgoing: self.outgoing.clone(),
                }),
            },
            overlay: params["overlay"].as_bool().unwrap_or(false),
            overlay_options: params.get("overlayOptions").cloned(),
            done,
            handle_key: None,
            blocked: None,
            cancel: Default::default(),
        };
        self.state.panels.insert(surface.into(), Panel { lines, done: sender });
        let ui = runner.bindings().ui;
        let outgoing = self.outgoing.clone();
        tokio::spawn(async move {
            let result = ui.custom(request).await.map(|result| json!({"result":result})).map_err(anyhow::Error::msg);
            respond(&outgoing, id, result);
        });
        Ok(())
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        self.closed.cancel();
        lock(&self.pending).clear();
    }
}

fn respond(outgoing: &mpsc::UnboundedSender<Message>, id: u64, result: Result<Value>) {
    let result = result.map_err(|error| json!({"code":-32000,"message":error.to_string()}));
    let _ = outgoing.send(Message::Response { id, result });
}

struct LibraryTool {
    peer: Weak<Peer>,
    spec: ToolDescriptor,
    api: ToolApi,
}

#[async_trait::async_trait]
impl AgentTool for LibraryTool {
    fn name(&self) -> &str {
        &self.spec.name
    }
    fn label(&self) -> &str {
        &self.spec.label
    }
    fn description(&self) -> &str {
        &self.spec.description
    }
    fn parameters(&self) -> Value {
        self.spec.parameters.clone()
    }
    fn prompt_snippet(&self) -> Option<&str> {
        self.spec.prompt_snippet.as_deref()
    }
    fn prompt_guidelines(&self) -> Vec<String> {
        self.spec.prompt_guidelines.clone().unwrap_or_default()
    }

    fn execution_mode(&self) -> Option<ToolExecutionMode> {
        match self.spec.execution_mode.as_deref() {
            Some("sequential") => Some(ToolExecutionMode::Sequential),
            Some("parallel") => Some(ToolExecutionMode::Parallel),
            _ => None,
        }
    }

    async fn execute(
        &self,
        id: &str,
        args: Value,
        cancel: CancellationToken,
        update: ToolUpdateCallback,
    ) -> Result<AgentToolResult> {
        let peer = self.peer.upgrade().context("extension connection closed")?;
        let result = peer
            .call(cancel, |request_id| Message::Tool {
                id: request_id,
                api: self.api,
                call_id: id.into(),
                args,
                update,
            })
            .await?;
        Ok(serde_json::from_value(result)?)
    }
}

impl Plugin {
    pub(super) fn stop(&self) {
        self.peer.closed.cancel();
    }

    pub(super) async fn shutdown(&self) {
        let _ = tokio::time::timeout(Duration::from_secs(2), self.call("shutdown", Value::Null)).await;
        self.stop();
        let _ = tokio::time::timeout(Duration::from_secs(2), self.peer.finished.cancelled()).await;
    }
}

impl Drop for Plugin {
    fn drop(&mut self) {
        self.stop();
    }
}

pub(super) fn merge_registry(mut registry: Registry, plugins: &[Arc<Plugin>]) -> Registry {
    for plugin in plugins {
        registry.tools.extend(plugin.registry.tools.iter().cloned());
    }
    registry
}

pub(super) async fn dispatch(
    runner: &ExtensionRunner,
    kind: &str,
    args: super::ops::Args,
) -> Result<pi_js::HostValue, pi_js::JsError> {
    let path = args.str(0)?;
    let method = args.str(1)?;
    let params = args.json(2);
    let plugin = lock(&runner.libraries)
        .iter()
        .find(|plugin| plugin.path == path)
        .cloned()
        .ok_or_else(|| super::ops::error(format!("library extension is closed: {path}")))?;
    let result = match kind {
        "request" => plugin.call(&method, params).await,
        "notify" => plugin
            .peer
            .outgoing
            .send(Message::Notification { method, params })
            .map(|_| Value::Null)
            .map_err(anyhow::Error::from),
        other => return Err(super::ops::error(format!("unknown extension library operation {other}"))),
    };
    result.map(Into::into).map_err(|error| super::ops::error(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancelling_a_request_notifies_the_extension_and_releases_pending_state() {
        let (outgoing, mut messages) = mpsc::unbounded_channel();
        let peer = Arc::new(Peer {
            outgoing,
            pending: Arc::default(),
            closed: CancellationToken::new(),
            finished: CancellationToken::new(),
            id: AtomicU64::new(1),
        });
        let cancel = CancellationToken::new();
        let request = {
            let cancel = cancel.clone();
            let peer = peer.clone();
            tokio::spawn(async move { peer.request("command.run", json!({"name":"todos"}), cancel).await })
        };
        let Message::Request { id, method, .. } = messages.recv().await.unwrap() else {
            panic!("expected an extension request");
        };
        assert_eq!(method, "command.run");
        cancel.cancel();
        assert!(request.await.unwrap().is_err());
        assert!(matches!(messages.recv().await, Some(Message::Cancel(cancelled)) if cancelled == id));
        assert!(lock(&peer.pending).is_empty());
    }
}
