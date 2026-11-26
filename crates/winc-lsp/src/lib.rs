//! 语言服务器协议（LSP）客户端。
//!
//! 目前只接入方法补全（`textDocument/completion`，以及按需的 `completionItem/resolve`）。
//! 转到定义仍由编辑器自己按文本查找（见 `winc_editor::definition`），两者互不依赖：
//! 自研跳转每次都在内存中的最新文本上实时查找，补全插入后无需刷新任何索引。
//!
//! 结构：
//! - `jsonrpc`：`Content-Length` 帧的读写和消息分类；
//! - `utf16`：编辑器的 `char` 偏移与 LSP 的 UTF-16 行列之间的转换；
//! - `protocol`：协议里用到的数据（能力、补全项）的宽容解析；
//! - `snippet`：去掉代码片段（Snippet）占位符；
//! - `uri`：本地路径与 `file://` URI 的互转；
//! - `session`：一个语言服务器子进程：读、写、错误输出各一个线程，会话线程持有文档镜像；
//! - `manager`：按（服务器、工作区根目录）复用会话的进程池，界面层只和它打交道。
//!
//! 线程模型：界面线程只做「投递命令」和「收取结果」两件事，绝不同步等待服务器；
//! 文档全文只在会话第一次打开文档时从界面线程复制一次，之后的编辑以增量变更发送。
//!
//! 配置写在用户配置的 `lsp` 一节（见 `winc_config::Config`），例如：
//!
//! ```json
//! {
//!   "lsp": {
//!     "enabled": true,
//!     "maxFileSize": 4,
//!     "timeoutMs": 200,
//!     "servers": [
//!       {
//!         "name": "rust-analyzer",
//!         "languages": ["rust"],
//!         "command": "rust-analyzer",
//!         "triggerCharacters": [".", ":"],
//!         "initializationOptions": { "checkOnSave": false }
//!       }
//!     ]
//!   }
//! }
//! ```
//!
//! `maxFileSize` 的单位是 MB，`timeoutMs` 是单次补全的等待时长；超过大小上限的文件不启用
//! 补全。`languages` 写语言的 id（`rust`、`python`、`c` 等）或状态栏上显示的名字；
//! `extensions` 可以按扩展名另外匹配。

mod jsonrpc;
mod manager;
mod protocol;
mod session;
mod snippet;
mod uri;
mod utf16;

pub use manager::{CompletionRequest, Event, Host, LspSettings, ServerSpec, Wake};
pub use protocol::{CompletionItem, InsertFormat, ServerCapabilities, SyncKind, TextEdit};
pub use session::SyncChange;
pub use uri::{path_to_uri, uri_to_path};
pub use utf16::{offset_to_position, position_to_offset};
