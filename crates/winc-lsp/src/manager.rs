//! 语言服务器的进程池：按（服务器配置，工作区根目录）复用会话，界面层只和这里打交道。
//!
//! 同一个工作区里的多个文件共享同一个服务器进程；不同工作区（或没有打开目录时的单文件）
//! 各自一个。会话在第一次需要补全时才启动，打开大文件、启动编辑器本身都不启动任何进程。
//! 配置变了（服务器列表不同）时先关掉全部会话，下次补全时按新配置重启。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::time::Duration;

use ropey::Rope;
use winc_config::Json;

use crate::protocol::CompletionItem;
use crate::session::{self, Command, SessionHandle, SyncChange};
use crate::uri;

/// 一个语言服务器的配置。
#[derive(Debug, Clone, PartialEq)]
pub struct ServerSpec {
    /// 名字，只用于日志和错误提示（如 `rust-analyzer`）。
    pub name: String,
    /// 负责的语言 id（如 `rust`、`python`），可以多个。
    pub languages: Vec<String>,
    /// 另外按扩展名（不含点、小写）负责的文件；与 [`Self::languages`] 是「或」的关系。
    pub extensions: Vec<String>,
    /// 启动的命令（在 `PATH` 中查找，或写绝对路径）。
    pub command: String,
    /// 传给命令的参数。
    pub args: Vec<String>,
    /// 额外设置的环境变量。
    pub env: Vec<(String, String)>,
    /// `initialize` 请求里的 `initializationOptions`。
    pub initialization_options: Option<Json>,
    /// 建议的补全触发字符；服务器在 `initialize` 应答中声明的触发字符也一并生效。
    pub trigger_characters: Vec<String>,
    /// 这个服务器处理的最大文档字节数；为 `None` 时用 [`LspSettings::max_file_size`]。
    pub max_file_size: Option<u64>,
}

/// 补全相关的全局设置。
#[derive(Debug, Clone, PartialEq)]
pub struct LspSettings {
    /// 总开关；关闭时不与任何服务器通信。
    pub enabled: bool,
    /// 处理的最大文档字节数：更大的文件不启用补全，保证大文件打开和编辑不受影响。
    pub max_file_size: u64,
    /// 单次补全请求的等待时长。
    pub timeout: Duration,
    /// 配置的服务器。
    pub servers: Vec<ServerSpec>,
}

impl Default for LspSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            max_file_size: 4 << 20,
            timeout: Duration::from_millis(200),
            servers: Vec::new(),
        }
    }
}

impl LspSettings {
    /// 从用户配置构造。
    ///
    /// 文件大小上限、超时用配置中的值（单位分别是 MiB、毫秒），没写时用默认值。
    pub fn from_config(config: &winc_config::Config) -> LspSettings {
        let servers = config
            .lsp_servers
            .iter()
            .filter(|server| !server.command.trim().is_empty())
            .map(|server| ServerSpec {
                name: if server.name.is_empty() {
                    server.command.clone()
                } else {
                    server.name.clone()
                },
                languages: server.languages.clone(),
                extensions: server.extensions.clone(),
                command: server.command.clone(),
                args: server.args.clone(),
                env: server
                    .env
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect(),
                initialization_options: server.initialization_options.clone(),
                trigger_characters: server.trigger_characters.clone(),
                max_file_size: server.max_file_size.map(|mb| mb << 20),
            })
            .collect();
        LspSettings {
            enabled: config.lsp_enabled.unwrap_or(true),
            max_file_size: config.lsp_max_file_size.unwrap_or(4) << 20,
            timeout: Duration::from_millis(config.lsp_timeout_ms.unwrap_or(200)),
            servers,
        }
    }

    /// 是否配置了任何服务器。
    pub fn has_servers(&self) -> bool {
        self.enabled && !self.servers.is_empty()
    }

    /// 返回负责（语言 id，文件名）的服务器下标，按配置中的顺序。
    pub fn matching(&self, language_id: &str, file_name: &str) -> Vec<usize> {
        let extension = file_name
            .rsplit_once('.')
            .map(|(_, ext)| ext.to_ascii_lowercase());
        self.servers
            .iter()
            .enumerate()
            .filter(|(_, spec)| {
                spec.languages.iter().any(|id| id == language_id)
                    || extension
                        .as_deref()
                        .is_some_and(|ext| spec.extensions.iter().any(|e| e == ext))
            })
            .map(|(index, _)| index)
            .collect()
    }

    /// 返回某个文件适用的触发字符：配置与服务器声明的并集。
    ///
    /// 服务器声明的触发字符要等它启动并完成 `initialize` 之后才知道；在那之前只有配置里的。
    pub fn trigger_characters(&self, indexes: &[usize]) -> Vec<char> {
        let mut out = Vec::new();
        for &index in indexes {
            if let Some(spec) = self.servers.get(index) {
                for trigger in &spec.trigger_characters {
                    if let Some(c) = trigger.chars().next()
                        && !out.contains(&c)
                    {
                        out.push(c);
                    }
                }
            }
        }
        out
    }
}

/// 会话的键：服务器在配置中的下标，和工作区根目录（没有打开目录时为 `None`）。
type Key = (usize, Option<PathBuf>);

/// 一次补全请求。
pub struct CompletionRequest<'a> {
    /// 文件的语言 id（如 `rust`）。
    pub language_id: &'a str,
    /// 文件名（含扩展名），用于按扩展名匹配服务器。
    pub file_name: &'a str,
    /// 文件的 URI（由 [`uri::path_to_uri`] 得到）。
    pub uri: &'a str,
    /// 工作区根目录。
    pub root: Option<&'a Path>,
    /// 光标位置（`char` 偏移）。
    pub offset: usize,
    /// 文档全文的当前快照；只在会话第一次打开这份文档时复制。
    pub text: &'a Rope,
    /// 文档的字节数，用于大文件保护。
    pub size: u64,
    /// 触发补全的字符（按键触发的补全为 `None`）。
    pub trigger: Option<char>,
}

/// 会话交回界面的事件。
#[derive(Debug)]
pub enum Event {
    /// 一个服务器返回了补全项。`seq` 对应请求时分配的序号。
    Completion {
        /// 请求序号。
        seq: u64,
        /// 服务器在配置中的下标。
        server: usize,
        /// 补全项。
        items: Vec<CompletionItem>,
        /// 服务器表示列表不完整（继续输入时应当重新请求）。
        incomplete: bool,
    },
    /// 补全项的详情（`completionItem/resolve`）已返回。
    Resolved {
        /// 请求补全时的序号。
        seq: u64,
        /// 服务器在配置中的下标。
        server: usize,
        /// 补全项在返回列表中的下标。
        index: usize,
        /// 补上详情之后的条目；失败时为 `None`。
        item: Option<Box<CompletionItem>>,
    },
    /// 请求失败或被服务器拒绝。
    Failed {
        /// 请求序号；会话启动失败时为 0。
        seq: u64,
        /// 服务器在配置中的下标。
        server: usize,
        /// 失败原因（含服务器标准错误的末尾几行）。
        message: String,
    },
    /// 请求超时（服务器未在限定时间内应答，已发送 `$/cancelRequest`）。
    TimedOut {
        /// 请求序号。
        seq: u64,
        /// 服务器在配置中的下标。
        server: usize,
    },
}

/// 会话交回事件之后调用：唤醒界面线程（通常是往事件循环里投一个事件）。
pub type Wake = std::sync::Arc<dyn Fn() + Send + Sync>;

/// 语言服务器的进程池。
pub struct Host {
    settings: LspSettings,
    sessions: HashMap<Key, SessionHandle>,
    inbox: Receiver<Event>,
    events: Sender<Event>,
    /// 收到事件时唤醒界面线程。
    wake: Option<Wake>,
    /// 各文档已在哪些会话中打开（按 URI）。
    open: HashMap<String, HashSet<Key>>,
    /// 每个补全请求对应的会话（`resolve` 时找回去）：（服务器下标，请求序号）→ 键。
    issued: HashMap<(usize, u64), Key>,
    /// 补全请求的序号，单调递增。
    seq: u64,
}

impl Host {
    /// 按 `settings` 创建空的进程池：不启动任何进程。
    pub fn new(settings: LspSettings) -> Host {
        let (events, inbox) = mpsc::channel();
        Host {
            settings,
            sessions: HashMap::new(),
            inbox,
            events,
            wake: None,
            open: HashMap::new(),
            issued: HashMap::new(),
            seq: 0,
        }
    }

    /// 设置收到事件时唤醒界面线程的回调。
    ///
    /// 界面线程在事件循环里处理事件（见 [`Self::poll`]）；后台的会话线程收到应答后调用它，
    /// 界面不必轮询。
    pub fn set_wake(&mut self, wake: Wake) {
        self.wake = Some(wake);
    }

    /// 返回当前设置。
    pub fn settings(&self) -> &LspSettings {
        &self.settings
    }

    /// 更换设置。服务器列表变了时关闭全部会话（文档在下次补全时按新配置重新打开）。
    pub fn configure(&mut self, settings: LspSettings) {
        if settings.servers != self.settings.servers {
            self.shutdown();
        }
        self.settings = settings;
    }

    /// 返回负责（语言 id，文件名）的服务器下标。
    pub fn matching(&self, language_id: &str, file_name: &str) -> Vec<usize> {
        if !self.settings.enabled {
            return Vec::new();
        }
        self.settings.matching(language_id, file_name)
    }

    /// 返回配置中服务器声明的触发字符（不含服务器启动后补充的）。
    pub fn trigger_characters(&self, indexes: &[usize]) -> Vec<char> {
        self.settings.trigger_characters(indexes)
    }

    /// 向所有负责这个文件的服务器发起补全请求，返回请求序号；没有可用的服务器时返回 `None`。
    ///
    /// 第一次用到时启动对应的服务器进程；文档第一次需要补全时发送全文（`didOpen`）。
    /// 文档超过大小上限的服务器跳过。
    pub fn complete(&mut self, request: CompletionRequest<'_>) -> Option<u64> {
        if !self.settings.enabled {
            return None;
        }
        let indexes = self
            .settings
            .matching(request.language_id, request.file_name);
        if indexes.is_empty() {
            return None;
        }
        self.seq += 1;
        let seq = self.seq;
        // `resolve` 只会问到最近的请求，更早的对应关系不再保留。
        self.issued.retain(|(_, s), _| *s + 16 > seq);
        let mut issued = false;
        for index in indexes {
            let limit = {
                let spec = &self.settings.servers[index];
                spec.max_file_size.unwrap_or(self.settings.max_file_size)
            };
            if request.size > limit {
                continue;
            }
            let key = (index, request.root.map(Path::to_path_buf));
            let Some(handle) = self.session(key.clone()).cloned() else {
                continue;
            };
            // 文档第一次在这个会话中打开：发送全文。
            let opened = self.open.entry(request.uri.to_owned()).or_default();
            if opened.insert(key.clone()) {
                handle.send(Command::Open {
                    uri: request.uri.to_owned(),
                    language_id: request.language_id.to_owned(),
                    text: request.text.to_string(),
                });
            }
            if handle.send(Command::Complete {
                uri: request.uri.to_owned(),
                offset: request.offset,
                seq,
                trigger: request.trigger,
            }) {
                self.issued.insert((index, seq), key);
                issued = true;
            }
        }
        issued.then_some(seq)
    }

    /// 文档的内容变了：把增量转给已经打开这份文档的会话；没有打开的会话不受影响。
    pub fn changed(&mut self, uri: &str, changes: &[SyncChange]) {
        let Some(keys) = self.open.get(uri) else {
            return;
        };
        let changes = changes.to_vec();
        for key in keys.clone() {
            if let Some(handle) = self.sessions.get(&key) {
                handle.send(Command::Change {
                    uri: uri.to_owned(),
                    changes: changes.clone(),
                });
            }
        }
    }

    /// 文档在编辑器中关闭：让各会话忘记这份文档。
    pub fn closed(&mut self, uri: &str) {
        if let Some(keys) = self.open.remove(uri) {
            for key in keys {
                if let Some(handle) = self.sessions.get(&key) {
                    handle.send(Command::Close {
                        uri: uri.to_owned(),
                    });
                }
            }
        }
    }

    /// 请求补全项的详情；服务器不支持时什么也不做。
    pub fn resolve(&mut self, server: usize, seq: u64, index: usize, item: Json) {
        // 优先找到发起这次补全的会话；找不到时退回该服务器的任一会话。
        let key = self
            .issued
            .get(&(server, seq))
            .cloned()
            .or_else(|| self.session_of(server));
        let Some(key) = key else {
            return;
        };
        if let Some(handle) = self.sessions.get(&key) {
            handle.send(Command::Resolve { seq, index, item });
        }
    }

    /// 取出一条已完成的事件；没有时返回 `None`。
    pub fn poll(&mut self) -> Option<Event> {
        match self.inbox.try_recv() {
            Ok(event) => {
                // 启动失败的会话不再可用：丢掉它，下次补全时重新启动。
                if let Event::Failed { seq: 0, server, .. } = &event {
                    let stale: Vec<Key> = self
                        .sessions
                        .keys()
                        .filter(|(index, _)| index == server)
                        .cloned()
                        .collect();
                    for key in stale {
                        self.sessions.remove(&key);
                    }
                }
                Some(event)
            }
            Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => None,
        }
    }

    /// 关闭全部会话（标准流程：`shutdown` → `exit`，超时强制终止）。
    ///
    /// 各会话在各自的线程里完成关闭，这里只发起，不等待。
    pub fn shutdown(&mut self) {
        for (_, handle) in self.sessions.drain() {
            handle.send(Command::Shutdown);
        }
        self.open.clear();
        self.issued.clear();
    }

    /// 返回（或启动）键 `key` 对应的会话。
    fn session(&mut self, key: Key) -> Option<&SessionHandle> {
        if !self.sessions.contains_key(&key) {
            let (index, root) = &key;
            let spec = self.settings.servers.get(*index)?;
            let root_uri = root.as_deref().and_then(uri::path_to_uri);
            let handle = session::start(
                Arc::new(spec.clone()),
                root_uri,
                *index,
                self.events.clone(),
                self.wake.clone(),
                self.settings.timeout,
            );
            match handle {
                Ok(handle) => {
                    self.sessions.insert(key.clone(), handle);
                }
                Err(error) => {
                    let event = Event::Failed {
                        seq: 0,
                        server: *index,
                        message: format!("{}: {error}", spec.name),
                    };
                    if self.events.send(event).is_ok()
                        && let Some(wake) = &self.wake
                    {
                        wake();
                    }
                    return None;
                }
            }
        }
        self.sessions.get(&key)
    }

    /// 返回某个服务器的任一会话的键（`resolve` 用）。
    fn session_of(&self, server: usize) -> Option<Key> {
        self.sessions
            .keys()
            .find(|(index, _)| *index == server)
            .cloned()
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(name: &str, languages: &[&str], extensions: &[&str]) -> ServerSpec {
        ServerSpec {
            name: name.to_owned(),
            languages: languages.iter().map(|s| (*s).to_owned()).collect(),
            extensions: extensions.iter().map(|s| (*s).to_owned()).collect(),
            command: "true".to_owned(),
            args: Vec::new(),
            env: Vec::new(),
            initialization_options: None,
            trigger_characters: vec![".".to_owned()],
            max_file_size: None,
        }
    }

    #[test]
    fn matching_servers_by_language_and_extension() {
        let settings = LspSettings {
            servers: vec![
                spec("rust-analyzer", &["rust"], &[]),
                spec("ts", &[], &["ts", "tsx"]),
            ],
            ..LspSettings::default()
        };
        assert_eq!(settings.matching("rust", "main.rs"), vec![0]);
        assert_eq!(settings.matching("typescript", "a.tsx"), vec![1]);
        assert_eq!(settings.matching("plain", "a.txt"), Vec::<usize>::new());
    }

    #[test]
    fn disabled_host_issues_nothing() {
        let settings = LspSettings {
            enabled: false,
            servers: vec![spec("s", &["rust"], &[])],
            ..LspSettings::default()
        };
        let mut host = Host::new(settings);
        let text = Rope::from_str("fn main() {}");
        let request = CompletionRequest {
            language_id: "rust",
            file_name: "main.rs",
            uri: "file:///tmp/main.rs",
            root: None,
            offset: 0,
            text: &text,
            size: 12,
            trigger: None,
        };
        assert!(host.complete(request).is_none());
    }

    #[test]
    fn no_configured_servers_start_nothing() {
        // 没有写 `lsp.servers` 时编辑器完全不碰语言服务器：请求直接返回，不启动任何进程。
        let mut host = Host::new(LspSettings::default());
        let text = Rope::from_str("fn main() {}");
        let request = CompletionRequest {
            language_id: "rust",
            file_name: "main.rs",
            uri: "file:///tmp/main.rs",
            root: None,
            offset: 0,
            text: &text,
            size: 12,
            trigger: Some('n'),
        };
        assert!(host.complete(request).is_none());
        assert!(host.poll().is_none());
    }

    #[test]
    fn oversized_documents_are_skipped() {
        let settings = LspSettings {
            max_file_size: 10,
            servers: vec![spec("s", &["rust"], &[])],
            ..LspSettings::default()
        };
        let mut host = Host::new(settings);
        let text = Rope::from_str("fn main() {}");
        let request = CompletionRequest {
            language_id: "rust",
            file_name: "main.rs",
            uri: "file:///tmp/main.rs",
            root: None,
            offset: 0,
            text: &text,
            size: 11,
            trigger: None,
        };
        assert!(host.complete(request).is_none());
    }

    #[test]
    fn settings_come_from_the_user_config() {
        let config = winc_config::Config {
            lsp_enabled: Some(false),
            lsp_max_file_size: Some(8),
            lsp_timeout_ms: Some(120),
            lsp_servers: vec![
                winc_config::LspServer {
                    name: String::new(),
                    languages: vec!["rust".to_owned()],
                    command: "rust-analyzer".to_owned(),
                    ..winc_config::LspServer::default()
                },
                // 没有命令的服务器被忽略。
                winc_config::LspServer::default(),
            ],
            ..winc_config::Config::default()
        };
        let settings = LspSettings::from_config(&config);
        assert!(!settings.enabled);
        assert_eq!(settings.max_file_size, 8 << 20);
        assert_eq!(settings.timeout, Duration::from_millis(120));
        assert_eq!(settings.servers.len(), 1);
        // 名字没写时用命令名。
        assert_eq!(settings.servers[0].name, "rust-analyzer");

        // 没写时取默认值：启用、4 MB、250 毫秒。
        let defaults = LspSettings::from_config(&winc_config::Config::default());
        assert!(defaults.enabled);
        assert_eq!(defaults.max_file_size, 4 << 20);
        assert_eq!(defaults.timeout, Duration::from_millis(200));
        assert!(!defaults.has_servers());
    }

    #[test]
    fn trigger_characters_are_collected() {
        let mut first = spec("a", &["rust"], &[]);
        first.trigger_characters = vec![".".to_owned(), ":".to_owned()];
        let mut second = spec("b", &["rust"], &[]);
        second.trigger_characters = vec![":".to_owned(), "$".to_owned()];
        let settings = LspSettings {
            servers: vec![first, second],
            ..LspSettings::default()
        };
        assert_eq!(settings.trigger_characters(&[0, 1]), vec!['.', ':', '$']);
    }
}
