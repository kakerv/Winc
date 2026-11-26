//! 一个语言服务器子进程的会话：进程、收发线程和文档镜像都由会话线程独占。
//!
//! 线程分工（防止 `stdio` 管道满了两头互相等待）：
//! - **写线程**：从一个通道取出要发的消息，逐条写成帧。界面线程发消息只是投递，从不同步等待；
//! - **读线程**：持续读取标准输出、解析帧。应答交给会话线程，服务器发来的请求当即按规范回包
//!   （`workspace/configuration` 等），不处理的回 `MethodNotFound`，服务器不会因此挂起；
//! - **错误输出线程**：把标准错误读空并记下末尾几行。不读会填满管道、把服务器卡死；
//! - **会话线程**（本模块的主体）：持有各文档的镜像 `Rope` 和版本号，按能力声明发送
//!   `didOpen`/`didChange`/`didClose`，发起补全并处理超时、取消和过期应答。
//!
//! 界面线程只通过命令通道和事件通道与这里往来，从不阻塞。

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command as ProcessCommand, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use ropey::Rope;
use winc_config::Json;

use crate::jsonrpc::{self, Incoming, ResponseBody};
use crate::manager::{Event, ServerSpec};
use crate::protocol::{self, ServerCapabilities, SyncKind};
use crate::utf16;

/// 等待 `initialize` 应答的最长时间。
///
/// 重型服务器（JVM 系）启动常要几秒，不能用补全的超时；超过这个时长视为启动失败。
const INIT_TIMEOUT: Duration = Duration::from_secs(30);
/// 关闭时等待 `shutdown` 应答的时长，超过后直接 `exit` 并强制终止。
const SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(500);
/// `exit` 之后等待进程自行退出的时长，超过后强制终止。
const EXIT_GRACE: Duration = Duration::from_millis(300);
/// 待发送的增量变更达到这么多条时立即发送，不等到下一次补全：限制内存占用。
const MAX_PENDING_CHANGES: usize = 512;
/// 标准错误保留的行数，供启动失败时报告。
const STDERR_LINES: usize = 20;
/// 每个会话第一次补全的等待时长：服务器刚启动，可能还在建立索引，比常规超时长。
const FIRST_COMPLETION_TIMEOUT: Duration = Duration::from_millis(2000);

/// 一处文档修改：`start` 是 `char` 偏移，`removed` 和 `inserted` 是替换前后的文字。
///
/// 同一个文档的多次修改按应用顺序排列，每一处的 `start` 是应用之前各处的修改之后的位置
/// （与编辑器事务中 `changes` 的语义相同）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncChange {
    /// 修改的起点（`char` 偏移）。
    pub start: usize,
    /// 被删除的文本。
    pub removed: String,
    /// 插入的文本。
    pub inserted: String,
}

/// 界面投递给会话的命令。
pub(crate) enum Command {
    /// 文档在编辑器中打开（第一次需要补全时）：发送 `didOpen`（首次时先 `initialize`）。
    Open {
        uri: String,
        language_id: String,
        text: String,
    },
    /// 文档的内容变了：暂存增量，下一次发送时合并成一批 `didChange`。
    Change {
        uri: String,
        changes: Vec<SyncChange>,
    },
    /// 文档在编辑器中关闭：发送 `didClose`。
    Close { uri: String },
    /// 请求补全。`seq` 是界面分配的请求序号，用于丢弃过期的结果。
    Complete {
        uri: String,
        offset: usize,
        seq: u64,
        trigger: Option<char>,
    },
    /// 请求补全项的详情（`completionItem/resolve`）。
    Resolve { seq: u64, index: usize, item: Json },
    /// 关闭会话：`shutdown` → `exit`，超时强制终止。
    Shutdown,
}

/// 会话线程的输入：界面投递的命令，或读线程交回的应答。
///
/// 两者走同一个通道：会话空闲时阻塞等待，任何一边到来都立即唤醒，补全应答不必等到下一次
/// 命令或超时才被处理。
enum Input {
    /// 界面投递的命令。
    Command(Command),
    /// 服务器的一条应答。
    Response { id: i64, body: ResponseBody },
    /// 标准输出已关闭，服务器不再应答。
    Exited,
}

/// 会话线程的句柄。
#[derive(Clone)]
pub(crate) struct SessionHandle {
    tx: Sender<Input>,
}

impl SessionHandle {
    /// 投递命令；会话已经结束时返回 `false`。
    pub(crate) fn send(&self, command: Command) -> bool {
        self.tx.send(Input::Command(command)).is_ok()
    }
}

/// 一次补全请求的等待状态。
struct Pending {
    id: i64,
    seq: u64,
    started: Instant,
    deadline: Instant,
}

/// 一个已打开的文档在服务器一侧的镜像。
struct Doc {
    text: Rope,
    /// 已发送的版本号；`didOpen` 为 0，每批 `didChange` 加 1。
    version: i64,
    /// 尚未发送的增量变更，按应用顺序排列。
    pending: Vec<SyncChange>,
}

/// 启动会话线程，返回投递命令的句柄。
///
/// `server` 是服务器在配置中的下标，事件里原样带回；`root_uri` 是工作区根目录的 URI
/// （没有打开目录时为 `None`）。
pub(crate) fn start(
    spec: Arc<ServerSpec>,
    root_uri: Option<String>,
    server: usize,
    events: Sender<Event>,
    wake: Option<crate::manager::Wake>,
    timeout: Duration,
) -> std::io::Result<SessionHandle> {
    let mut process = ProcessCommand::new(&spec.command);
    process
        .args(&spec.args)
        .envs(spec.env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // 服务器自成进程组：关闭时连同它启动的子进程一起终止，避免重型服务器在后台残留。
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        process.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW：不为语言服务器弹出控制台窗口。
        process.creation_flags(0x0800_0000);
    }
    let child = process.spawn()?;
    let mut guard = ChildGuard {
        pid: child.id(),
        child: Some(child),
    };

    let stdin = guard.child.as_mut().and_then(|c| c.stdin.take());
    let stdout = guard.child.as_mut().and_then(|c| c.stdout.take());
    let stderr = guard.child.as_mut().and_then(|c| c.stderr.take());
    let (Some(stdin), Some(stdout), Some(stderr)) = (stdin, stdout, stderr) else {
        return Err(std::io::Error::other("语言服务器的标准输入输出不可用"));
    };

    let (input_tx, input_rx) = mpsc::channel();
    let (writer_tx, writer_rx) = mpsc::channel::<Json>();
    let stderr_log = Arc::new(Mutex::new(VecDeque::new()));

    thread::Builder::new()
        .name("winc-lsp-writer".to_owned())
        .spawn(move || write_loop(stdin, writer_rx))
        .map_err(std::io::Error::other)?;
    thread::Builder::new()
        .name("winc-lsp-reader".to_owned())
        .spawn({
            let writer = writer_tx.clone();
            let input = input_tx.clone();
            move || read_loop(stdout, writer, input)
        })
        .map_err(std::io::Error::other)?;
    thread::Builder::new()
        .name("winc-lsp-stderr".to_owned())
        .spawn({
            let stderr_log = Arc::clone(&stderr_log);
            move || drain_stderr(stderr, stderr_log)
        })
        .map_err(std::io::Error::other)?;

    let name = spec.name.clone();
    let init_options = spec.initialization_options.clone();
    thread::Builder::new()
        .name("winc-lsp-session".to_owned())
        .spawn(move || {
            let mut session = Session {
                name,
                root_uri,
                server,
                events,
                wake,
                timeout,
                completed_once: false,
                writer: writer_tx,
                input: input_rx,
                backlog: VecDeque::new(),
                child: guard,
                stderr: stderr_log,
                caps: ServerCapabilities::default(),
                initialized: false,
                closed: false,
                docs: HashMap::new(),
                next_id: 1,
                completion: None,
                resolves: HashMap::new(),
            };
            session.run(init_options);
        })
        .map_err(std::io::Error::other)?;

    Ok(SessionHandle { tx: input_tx })
}

/// 子进程的守卫：会话线程无论正常结束还是 panic，退出时都终止进程并回收，不留僵尸进程。
struct ChildGuard {
    child: Option<Child>,
    pid: u32,
}

impl ChildGuard {
    /// 是否已经退出；已退出时顺带回收。
    fn exited(&mut self) -> bool {
        self.child
            .as_mut()
            .is_none_or(|child| !matches!(child.try_wait(), Ok(None)))
    }

    /// 在 `grace` 之内等待退出，超时后强制终止。
    fn terminate(&mut self, grace: Duration) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        let deadline = Instant::now() + grace;
        loop {
            match child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(10));
                }
                _ => break,
            }
        }
        kill_tree(&mut child, self.pid);
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        // 会话意外结束时（包括编辑器只关闭了这个会话），服务器不能留在后台。
        self.terminate(Duration::ZERO);
    }
}

/// 强制终止 `child` 及它启动的子进程。
fn kill_tree(child: &mut Child, pid: u32) {
    #[cfg(unix)]
    {
        // 进程组号等于会话启动时的进程号（见 `process_group(0)`）。
        #[allow(unsafe_code)]
        // SAFETY: `libc::kill` 只接收整数参数，不涉及指针或内存。
        unsafe {
            libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
        }
    }
    #[cfg(windows)]
    {
        let _ = ProcessCommand::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// 写线程：逐条编码、写出消息；通道关闭（会话结束）时释放标准输入，服务器随之退出。
fn write_loop(mut stdin: std::process::ChildStdin, rx: Receiver<Json>) {
    while let Ok(message) = rx.recv() {
        if jsonrpc::write_message(&mut stdin, &message).is_err() {
            break;
        }
    }
    let _ = stdin.flush();
}

/// 读线程：持续读取标准输出；服务器发来的请求当即回包，绝不让服务器等待。
fn read_loop(stdout: std::process::ChildStdout, writer: Sender<Json>, input: Sender<Input>) {
    let mut reader = BufReader::new(stdout);
    // 连接结束或帧损坏时循环退出：这个服务器不能再用了。
    while let Ok(Some(message)) = jsonrpc::read_message(&mut reader) {
        match jsonrpc::classify(message) {
            Some(Incoming::Response { id, body }) => {
                if input.send(Input::Response { id, body }).is_err() {
                    break;
                }
            }
            Some(Incoming::Request { id, method, params }) => {
                let reply = jsonrpc::default_reply(&id, &method, &params);
                if writer.send(reply).is_err() {
                    break;
                }
            }
            // 通知（日志、进度、诊断）目前不需要处理。
            Some(Incoming::Notification) | None => {}
        }
    }
    let _ = input.send(Input::Exited);
}

/// 错误输出线程：把标准错误读空，保留末尾几行。
fn drain_stderr(stderr: std::process::ChildStderr, log: Arc<Mutex<VecDeque<String>>>) {
    let mut reader = BufReader::new(stderr);
    let mut line = String::new();
    while reader.read_line(&mut line).is_ok_and(|n| n > 0) {
        let trimmed = line.trim_end();
        if !trimmed.is_empty() {
            let mut log = log
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if log.len() == STDERR_LINES {
                log.pop_front();
            }
            log.push_back(trimmed.to_owned());
        }
        line.clear();
    }
}

/// 会话线程的状态。
struct Session {
    /// 服务器名，日志和错误提示中用。
    name: String,
    /// 工作区根目录的 URI。
    root_uri: Option<String>,
    /// 服务器在配置中的下标，事件里原样带回。
    server: usize,
    /// 事件通道，交给界面线程。
    events: Sender<Event>,
    /// 发出事件后唤醒界面线程。
    wake: Option<crate::manager::Wake>,
    /// 单次补全的等待时长。
    timeout: Duration,
    /// 是否已经发出过补全请求：第一次放宽等待时长（服务器可能还在索引）。
    completed_once: bool,
    /// 发往写线程的消息通道。
    writer: Sender<Json>,
    /// 界面命令与读线程应答共用的输入通道。
    input: Receiver<Input>,
    /// `initialize` 期间收到的命令，握手完成后按顺序处理。
    backlog: VecDeque<Command>,
    child: ChildGuard,
    stderr: Arc<Mutex<VecDeque<String>>>,
    caps: ServerCapabilities,
    initialized: bool,
    /// 已经关闭（服务器退出或走完关闭流程），主循环随之结束。
    closed: bool,
    docs: HashMap<String, Doc>,
    next_id: i64,
    /// 正在等待应答的补全请求。
    completion: Option<Pending>,
    /// 正在等待应答的 `resolve` 请求：请求编号 →（序号，条目下标）。
    resolves: HashMap<i64, (u64, usize)>,
}

impl Session {
    /// 会话主循环。
    fn run(&mut self, init_options: Option<Json>) {
        loop {
            let wake = self.completion.as_ref().map(|pending| pending.deadline);
            let input = match wake {
                Some(deadline) => {
                    let wait = deadline.saturating_duration_since(Instant::now());
                    match self.input.recv_timeout(wait) {
                        Ok(input) => Some(input),
                        Err(RecvTimeoutError::Timeout) => None,
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
                None => match self.input.recv() {
                    Ok(input) => Some(input),
                    Err(_) => break,
                },
            };
            match input {
                Some(Input::Command(Command::Shutdown)) => break,
                Some(Input::Command(command)) => {
                    self.handle(command, init_options.as_ref());
                    self.drain_backlog(init_options.as_ref());
                }
                Some(Input::Response { id, body }) => self.response(id, body),
                Some(Input::Exited) => {
                    self.fail_pending("语言服务器已退出");
                    self.closed = true;
                }
                None => {}
            }
            self.check_timeout();
            if self.closed || self.child.exited() {
                break;
            }
        }
        // 命令通道断开（界面销毁了进程池）时也走完整的关闭流程。
        self.shutdown();
    }

    /// 处理 `initialize` 期间积压的命令。
    fn drain_backlog(&mut self, init_options: Option<&Json>) {
        while let Some(command) = self.backlog.pop_front() {
            self.handle(command, init_options);
        }
    }

    /// 处理一条命令。
    fn handle(&mut self, command: Command, init_options: Option<&Json>) {
        match command {
            Command::Open {
                uri,
                language_id,
                text,
            } => {
                if self.ensure_initialized(init_options) {
                    self.open(uri, language_id, text);
                }
            }
            Command::Change { uri, changes } => {
                let Some(doc) = self.docs.get_mut(&uri) else {
                    // 文档还没打开过：打开时会发全文，之前的增量不需要。
                    return;
                };
                doc.pending.extend(changes);
                let full = doc.pending.len() >= MAX_PENDING_CHANGES;
                if full {
                    self.flush(&uri);
                }
            }
            Command::Close { uri } => {
                if self.docs.remove(&uri).is_some() {
                    self.send(jsonrpc::notification(
                        "textDocument/didClose",
                        Json::object([(
                            "textDocument",
                            Json::object([("uri", Json::String(uri))]),
                        )]),
                    ));
                }
            }
            Command::Complete {
                uri,
                offset,
                seq,
                trigger,
            } => self.complete(uri, offset, seq, trigger),
            Command::Resolve { seq, index, item } => {
                if !self.initialized || !self.caps.resolve {
                    return;
                }
                let id = self.next_id();
                self.debug(&format!("resolve seq={seq} index={index} as id={id}"));
                self.resolves.insert(id, (seq, index));
                self.send(jsonrpc::request(id, "completionItem/resolve", item));
            }
            Command::Shutdown => {}
        }
    }

    /// 返回递增的请求编号。
    fn next_id(&mut self) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    /// 发送一条消息；写线程已经退出时忽略（主循环会发现并结束会话）。
    fn send(&self, message: Json) {
        let _ = self.writer.send(message);
    }

    /// 首次需要时完成 `initialize` 握手。
    fn ensure_initialized(&mut self, init_options: Option<&Json>) -> bool {
        if self.initialized {
            return true;
        }
        if self.closed {
            return false;
        }
        let id = self.next_id();
        let mut params = Json::object([
            ("processId", Json::Number(f64::from(std::process::id()))),
            (
                "clientInfo",
                Json::object([
                    ("name", Json::String("winc".to_owned())),
                    (
                        "version",
                        Json::String(env!("CARGO_PKG_VERSION").to_owned()),
                    ),
                ]),
            ),
            (
                "rootUri",
                self.root_uri.clone().map_or(Json::Null, Json::String),
            ),
            (
                "workspaceFolders",
                match &self.root_uri {
                    Some(uri) => Json::Array(vec![Json::object([
                        ("uri", Json::String(uri.clone())),
                        ("name", Json::String("workspace".to_owned())),
                    ])]),
                    None => Json::Null,
                },
            ),
            (
                "capabilities",
                Json::object([
                    (
                        "general",
                        Json::object([(
                            "positionEncodings",
                            Json::Array(vec![Json::String("utf-16".to_owned())]),
                        )]),
                    ),
                    (
                        "workspace",
                        Json::object([
                            ("configuration", Json::Bool(true)),
                            ("workspaceFolders", Json::Bool(true)),
                        ]),
                    ),
                    (
                        "textDocument",
                        Json::object([
                            (
                                "synchronization",
                                Json::object([
                                    ("dynamicRegistration", Json::Bool(false)),
                                    ("willSave", Json::Bool(false)),
                                    ("didSave", Json::Bool(false)),
                                ]),
                            ),
                            (
                                "completion",
                                Json::object([
                                    ("dynamicRegistration", Json::Bool(false)),
                                    (
                                        "completionItem",
                                        Json::object([
                                            ("snippetSupport", Json::Bool(false)),
                                            (
                                                "documentationFormat",
                                                Json::Array(vec![Json::String(
                                                    "plaintext".to_owned(),
                                                )]),
                                            ),
                                            ("insertReplaceSupport", Json::Bool(true)),
                                            (
                                                "resolveSupport",
                                                Json::object([(
                                                    "properties",
                                                    Json::Array(vec![
                                                        Json::String("documentation".to_owned()),
                                                        Json::String("detail".to_owned()),
                                                    ]),
                                                )]),
                                            ),
                                        ]),
                                    ),
                                    ("contextSupport", Json::Bool(true)),
                                ]),
                            ),
                        ]),
                    ),
                ]),
            ),
        ]);
        // 配置里写的 `initializationOptions` 原样带上。
        if let (Some(options), Json::Object(map)) = (init_options, &mut params) {
            map.insert("initializationOptions".to_owned(), options.clone());
        }
        self.send(jsonrpc::request(id, "initialize", params));

        let deadline = Instant::now() + INIT_TIMEOUT;
        loop {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                self.report_failure("initialize 超时");
                self.closed = true;
                return false;
            };
            match self.input.recv_timeout(remaining) {
                Ok(Input::Response {
                    id: got,
                    body: ResponseBody::Ok(result),
                }) if got == id => {
                    self.caps = protocol::capabilities(&result);
                    self.send(jsonrpc::notification(
                        "initialized",
                        Json::object([("capabilities", Json::Object(Default::default()))]),
                    ));
                    self.initialized = true;
                    return true;
                }
                Ok(Input::Response {
                    id: got,
                    body: ResponseBody::Err { message, .. },
                }) if got == id => {
                    self.report_failure(&format!("initialize 失败：{message}"));
                    self.closed = true;
                    return false;
                }
                // 握手期间收到的命令先积压，完成后按顺序处理。
                Ok(Input::Command(command)) => self.backlog.push_back(command),
                Ok(Input::Response { .. }) => {}
                Ok(Input::Exited) | Err(_) => {
                    self.report_failure("语言服务器在初始化时退出");
                    self.closed = true;
                    return false;
                }
            }
        }
    }

    /// 发送 `didOpen`。
    fn open(&mut self, uri: String, language_id: String, text: String) {
        if self.docs.contains_key(&uri) {
            return;
        }
        let params = Json::object([(
            "textDocument",
            Json::object([
                ("uri", Json::String(uri.clone())),
                ("languageId", Json::String(language_id)),
                ("version", Json::Number(0.0)),
                ("text", Json::String(text.clone())),
            ]),
        )]);
        self.send(jsonrpc::notification("textDocument/didOpen", params));
        self.docs.insert(
            uri,
            Doc {
                text: Rope::from_str(&text),
                version: 0,
                pending: Vec::new(),
            },
        );
    }

    /// 把文档暂存的增量变更合并成一批 `didChange` 发出；没有暂存的变更时什么也不做。
    fn flush(&mut self, uri: &str) {
        let Some(doc) = self.docs.get_mut(uri) else {
            return;
        };
        if doc.pending.is_empty() {
            return;
        }
        let started = Instant::now();
        let pending = std::mem::take(&mut doc.pending);
        let pending_count = pending.len();
        doc.version += 1;
        let changes = match self.caps.sync {
            // 服务器只支持全量同步：把应用之后的全文发过去。
            SyncKind::Full => {
                for change in &pending {
                    apply(&mut doc.text, change);
                }
                Json::Array(vec![Json::object([(
                    "text",
                    Json::String(doc.text.to_string()),
                )])])
            }
            // 没有声明同步或增量同步：发送每一处的范围和文本。
            SyncKind::None | SyncKind::Incremental => {
                let mut items = Vec::with_capacity(pending.len());
                for change in &pending {
                    let len = doc.text.len_chars();
                    let start = utf16::offset_to_position(&doc.text, change.start.min(len));
                    let end = utf16::offset_to_position(
                        &doc.text,
                        (change.start + change.removed.chars().count()).min(len),
                    );
                    apply(&mut doc.text, change);
                    items.push(Json::object([
                        (
                            "range",
                            Json::object([
                                ("start", position_json(start)),
                                ("end", position_json(end)),
                            ]),
                        ),
                        ("text", Json::String(change.inserted.clone())),
                    ]));
                }
                Json::Array(items)
            }
        };
        let params = Json::object([
            (
                "textDocument",
                Json::object([
                    ("uri", Json::String(uri.to_owned())),
                    ("version", Json::Number(doc.version as f64)),
                ]),
            ),
            ("contentChanges", changes),
        ]);
        self.send(jsonrpc::notification("textDocument/didChange", params));
        self.debug(&format!(
            "synced {} change(s) in {:?}",
            pending_count,
            started.elapsed()
        ));
    }

    /// 请求补全：先同步变更，再发送请求；替换掉尚未返回的上一个请求。
    fn complete(&mut self, uri: String, offset: usize, seq: u64, trigger: Option<char>) {
        if !self.initialized || !self.caps.completion {
            return;
        }
        if !self.docs.contains_key(&uri) {
            return;
        }
        // 取消上一个还在等待的请求，服务器可以提前停下。
        if let Some(pending) = self.completion.take() {
            self.cancel(pending.id);
        }
        // 先把暂存的编辑发给服务器，光标位置以同步之后的文本为准。
        self.flush(&uri);
        let Some(doc) = self.docs.get(&uri) else {
            return;
        };
        let position = utf16::offset_to_position(&doc.text, offset.min(doc.text.len_chars()));
        let context = match trigger {
            Some(character) => Json::object([
                ("triggerKind", Json::Number(2.0)),
                ("triggerCharacter", Json::String(character.to_string())),
            ]),
            None => Json::object([("triggerKind", Json::Number(1.0))]),
        };
        let params = Json::object([
            ("textDocument", Json::object([("uri", Json::String(uri))])),
            ("position", position_json(position)),
            ("context", context),
        ]);
        let id = self.next_id();
        self.send(jsonrpc::request(id, "textDocument/completion", params));
        let started = Instant::now();
        let timeout = if self.completed_once {
            self.timeout
        } else {
            self.timeout.max(FIRST_COMPLETION_TIMEOUT)
        };
        self.completed_once = true;
        self.completion = Some(Pending {
            id,
            seq,
            started,
            deadline: started + timeout,
        });
    }

    /// 发送 `$/cancelRequest`。
    fn cancel(&mut self, id: i64) {
        self.send(jsonrpc::notification(
            "$/cancelRequest",
            Json::object([("id", Json::Number(id as f64))]),
        ));
    }

    /// 处理一条应答。
    fn response(&mut self, id: i64, body: ResponseBody) {
        if self
            .completion
            .as_ref()
            .is_some_and(|pending| pending.id == id)
        {
            let pending = self.completion.take().expect("刚刚检查过");
            let latency = pending.started.elapsed();
            match body {
                ResponseBody::Ok(result) => {
                    let (items, incomplete) =
                        protocol::completion_response(&result, self.caps.resolve);
                    self.debug(&format!(
                        "completion seq={} returned {} items in {:?}",
                        pending.seq,
                        items.len(),
                        latency
                    ));
                    self.emit(Event::Completion {
                        seq: pending.seq,
                        server: self.server,
                        items,
                        incomplete,
                    });
                }
                ResponseBody::Err { code, message } => {
                    // 客户端自己取消的请求（`$/cancelRequest`）不是错误。
                    // JSON-RPC 扩展的错误码 `RequestCancelled`。
                    const REQUEST_CANCELLED: i64 = -32800;
                    if code != REQUEST_CANCELLED {
                        self.emit(Event::Failed {
                            seq: pending.seq,
                            server: self.server,
                            message,
                        });
                    }
                }
            }
            return;
        }
        if let Some((seq, index)) = self.resolves.remove(&id)
            && let ResponseBody::Ok(result) = body
        {
            let (mut items, _) = protocol::completion_response(&Json::Array(vec![result]), false);
            self.emit(Event::Resolved {
                seq,
                server: self.server,
                index,
                item: items.pop().map(Box::new),
            });
        }
    }

    /// 补全请求超时：取消请求并向界面报告，绝不无限等待。
    fn check_timeout(&mut self) {
        let Some(pending) = &self.completion else {
            return;
        };
        if Instant::now() < pending.deadline {
            return;
        }
        let pending = self.completion.take().expect("刚刚检查过");
        self.cancel(pending.id);
        self.debug(&format!("completion seq={} timed out", pending.seq));
        self.emit(Event::TimedOut {
            seq: pending.seq,
            server: self.server,
        });
    }

    /// 报告仍在等待的补全请求失败（服务器退出等）。
    fn fail_pending(&mut self, message: &str) {
        let Some(pending) = self.completion.take() else {
            return;
        };
        self.emit(Event::Failed {
            seq: pending.seq,
            server: self.server,
            message: message.to_owned(),
        });
    }

    /// 向界面报告会话失败，附上标准错误的末尾几行。
    fn report_failure(&self, message: &str) {
        let tail = self
            .stderr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .cloned()
            .collect::<Vec<_>>()
            .join("\n");
        let message = if tail.is_empty() {
            format!("{}: {message}", self.name)
        } else {
            format!("{}: {message}\n{tail}", self.name)
        };
        let seq = self.completion.as_ref().map_or(0, |pending| pending.seq);
        self.emit(Event::Failed {
            seq,
            server: self.server,
            message,
        });
    }

    /// 把事件交给界面线程，并唤醒它。
    fn emit(&self, event: Event) {
        if self.events.send(event).is_ok()
            && let Some(wake) = &self.wake
        {
            wake();
        }
    }

    /// 调试日志：设置环境变量 `WINC_LSP_LOG=1` 时输出到标准错误。
    fn debug(&self, message: &str) {
        debug_log(&self.name, message);
    }

    /// 标准的关闭流程：`shutdown` 请求 → 等应答（限时）→ `exit` 通知 → 等退出（限时）→ 强制终止。
    ///
    /// 可以重复调用。
    fn shutdown(&mut self) {
        if self.initialized && !self.closed {
            let id = self.next_id();
            self.send(jsonrpc::request(id, "shutdown", Json::Null));
            let deadline = Instant::now() + SHUTDOWN_TIMEOUT;
            while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
                match self.input.recv_timeout(remaining) {
                    Ok(Input::Response { id: got, .. }) if got == id => break,
                    Ok(Input::Exited) | Err(_) => break,
                    // 关闭期间到达的命令不再处理。
                    Ok(_) => {}
                }
            }
            self.send(jsonrpc::notification("exit", Json::Null));
        }
        self.closed = true;
        // 关闭写线程一侧，标准输入随之关闭，服务器收到 EOF 也会退出。
        let (tx, _rx) = mpsc::channel();
        drop(std::mem::replace(&mut self.writer, tx));
        self.child.terminate(EXIT_GRACE);
    }
}

/// 把一处增量应用到镜像文本上；起点超出文档的变更按替换全文处理（防御意外的状态）。
fn apply(text: &mut Rope, change: &SyncChange) {
    if change.start > text.len_chars() {
        *text = Rope::from_str(&change.inserted);
        return;
    }
    let start = change.start;
    let removed = change.removed.chars().count().min(text.len_chars() - start);
    if removed > 0 {
        text.remove(start..start + removed);
    }
    if !change.inserted.is_empty() {
        text.insert(start, &change.inserted);
    }
}

/// 把（行，列）写成 LSP 的 `Position` 对象。
fn position_json(position: (usize, usize)) -> Json {
    Json::object([
        ("line", Json::Number(position.0 as f64)),
        ("character", Json::Number(position.1 as f64)),
    ])
}

/// 调试日志的开关，在第一次使用时读取环境变量。
static DEBUG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

/// 调试日志：设置环境变量 `WINC_LSP_LOG=1` 时输出到标准错误。
pub(crate) fn debug_log(name: &str, message: &str) {
    if *DEBUG.get_or_init(|| std::env::var_os("WINC_LSP_LOG").is_some()) {
        eprintln!("winc-lsp[{name}]: {message}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_inserts_and_deletes() {
        let mut text = Rope::from_str("fn main() {}");
        apply(
            &mut text,
            &SyncChange {
                start: 3,
                removed: "main".to_owned(),
                inserted: "run".to_owned(),
            },
        );
        assert_eq!(text.to_string(), "fn run() {}");
        apply(
            &mut text,
            &SyncChange {
                start: 9,
                removed: String::new(),
                inserted: "-> i32 ".to_owned(),
            },
        );
        assert_eq!(text.to_string(), "fn run() -> i32 {}");
    }

    #[test]
    fn out_of_bounds_change_replaces_everything() {
        let mut text = Rope::from_str("abc");
        apply(
            &mut text,
            &SyncChange {
                start: 5,
                removed: String::new(),
                inserted: "xyz".to_owned(),
            },
        );
        assert_eq!(text.to_string(), "xyz");
    }

    #[test]
    fn sync_change_offsets_follow_application_order() {
        // 与编辑器事务一致：第二处变更的起点基于第一处生效后的文本。
        let mut text = Rope::from_str("ab\ncd");
        let changes = [
            SyncChange {
                start: 0,
                removed: "ab".to_owned(),
                inserted: "xyz".to_owned(),
            },
            SyncChange {
                start: 5,
                removed: "d".to_owned(),
                inserted: String::new(),
            },
        ];
        for change in &changes {
            apply(&mut text, change);
        }
        assert_eq!(text.to_string(), "xyz\nc");
    }
}
