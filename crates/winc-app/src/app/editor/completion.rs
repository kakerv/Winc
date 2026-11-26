//! LSP 方法补全：请求、候选列表、键选择与插入。
//!
//! 补全来自外部的语言服务器（见 `winc_lsp`）：首次需要时启动，编辑以增量同步，请求有超时、
//! 过期应答直接丢弃。转到定义仍由自研的正则查找完成（见 [`super::definition`]），两者互不依赖，
//! 补全插入后跳转立即命中新文字。
//!
//! 线程与状态：请求在语言服务器的会话线程里进行，界面线程只在编辑之后投递增量、在
//! `UserEvent::LspCompletion` 到来时收取结果，从不等待。

use std::path::Path;

use winc_core::{Lines, Selection};
use winc_editor::DocumentId;
use winc_i18n::t;
use winc_lsp::{CompletionItem, CompletionRequest, Event, LspSettings, SyncChange};
use winit::keyboard::{Key, NamedKey};

use super::*;

/// 列表中最多保留的候选数：服务器偶尔返回成千上万条，只留前面的。
pub(crate) const MAX_ITEMS: usize = 500;
/// 列表可见的行数，与绘制一致（多出的滚动）。
pub(crate) const VISIBLE_ROWS: usize = 10;

/// 一条候选及其出处。
pub(crate) struct Candidate {
    /// 服务器在配置中的下标。
    pub server: usize,
    /// 在服务器返回列表中的下标（`completionItem/resolve` 用）。
    pub index: usize,
    /// 补全项。
    pub item: CompletionItem,
    /// 是否已经请求过详情。
    pub resolved: bool,
}

/// 打开着的补全列表。
pub(crate) struct Open {
    /// 所在的文档。
    pub doc: DocumentId,
    /// 光标位置（`char` 偏移）。
    pub offset: usize,
    /// 没有 `textEdit` 时的替换范围（`char` 偏移）：当前输入的词。
    pub range: (usize, usize),
    /// 经过本地筛选的候选。
    pub items: Vec<Candidate>,
    /// 选中的一项。
    pub selected: usize,
    /// 显示的第一项。
    pub first: usize,
    /// 对应的请求序号。
    pub seq: u64,
    /// 按 Esc 收起；文字再变化（继续输入）时重新打开。
    pub dismissed: bool,
}

/// 一次已经发出、尚未收齐应答的补全请求。
struct Request {
    /// 请求序号。
    seq: u64,
    /// 文档。
    doc: DocumentId,
    /// 光标位置（`char` 偏移）。
    offset: usize,
    /// 当前输入的词（从 `prefix_start` 到光标）。
    prefix: String,
    /// 词的起点（`char` 偏移）。
    prefix_start: usize,
    /// 尚未应答的服务器。
    waiting: Vec<usize>,
    /// 已应答的候选。
    items: Vec<Candidate>,
}

/// 补全的状态。
#[derive(Default)]
pub(crate) struct Completions {
    /// 打开着的列表。
    pub open: Option<Open>,
    /// 正在进行的请求。
    pending: Option<Request>,
    /// 已经提示过启动失败的服务器，避免反复提示。
    pub failed: Vec<usize>,
}

impl App {
    /// 按配置重新装配语言服务器；服务器列表变了时关掉现有会话。
    pub(crate) fn configure_lsp(&mut self) {
        let settings = LspSettings::from_config(&self.config);
        let changed = settings.servers != self.lsp.settings().servers;
        self.lsp.configure(settings);
        if changed {
            self.completion.open = None;
            self.completion.pending = None;
            self.completion.failed.clear();
        }
    }

    /// 文档关闭或重新载入时让语言服务器忘掉它：下次补全时按最新内容重新打开。
    pub(in crate::app) fn lsp_forget_document(&mut self, doc: DocumentId) {
        if self
            .completion
            .open
            .as_ref()
            .is_some_and(|open| open.doc == doc)
        {
            self.completion.open = None;
        }
        if self
            .completion
            .pending
            .as_ref()
            .is_some_and(|request| request.doc == doc)
        {
            self.completion.pending = None;
        }
    }

    /// 把文档 `uri` 从语言服务器一侧关闭。`uri` 为 `None` 时什么也不做。
    pub(in crate::app) fn lsp_close(&mut self, uri: Option<String>) {
        if let Some(uri) = uri {
            self.lsp.closed(&uri);
        }
    }

    /// 返回文档对应的 `file://` URI；无法交给语言服务器的文档返回 `None`。
    pub(in crate::app) fn lsp_uri(doc: &winc_editor::Document) -> Option<String> {
        if !doc.shows_text() || doc.text().rope().is_none() {
            return None;
        }
        winc_lsp::path_to_uri(doc.path.as_deref()?)
    }

    /// 把文档自上次以来（`Document::take_changes`）的修改转发给已打开它的服务器。
    ///
    /// 返回是否有修改被转发。
    pub(in crate::app) fn lsp_sync(&mut self, doc: DocumentId) -> bool {
        if !self.lsp.settings().has_servers() {
            if let Some(index) = self.editor.index_of(doc)
                && let Some(document) = self.editor.documents.get_mut(index)
            {
                document.take_changes();
            }
            return false;
        }
        let Some(index) = self.editor.index_of(doc) else {
            return false;
        };
        let Some(document) = self.editor.documents.get_mut(index) else {
            return false;
        };
        let changes = document.take_changes();
        if changes.is_empty() {
            return false;
        }
        let Some(uri) = Self::lsp_uri(document) else {
            return false;
        };
        let changes: Vec<SyncChange> = changes
            .into_iter()
            .map(|change| SyncChange {
                start: change.start,
                removed: change.removed,
                inserted: change.inserted,
            })
            .collect();
        self.lsp.changed(&uri, &changes);
        true
    }

    /// 收取全部文档自上次以来的修改：每帧调用，覆盖不经 [`App::run`](crate::app::App::run)
    /// 的编辑路径（Vim 层的编辑、格式化等），已打开文档的服务器始终与内存中的文本一致。
    pub(in crate::app) fn lsp_sync_all(&mut self) {
        let enabled = self.lsp.settings().has_servers();
        let mut batched: Vec<(String, Vec<SyncChange>)> = Vec::new();
        for index in 0..self.editor.documents.len() {
            let Some(document) = self.editor.documents.get_mut(index) else {
                continue;
            };
            let changes = document.take_changes();
            if changes.is_empty() || !enabled {
                continue;
            }
            let Some(uri) = Self::lsp_uri(document) else {
                continue;
            };
            let changes: Vec<SyncChange> = changes
                .into_iter()
                .map(|change| SyncChange {
                    start: change.start,
                    removed: change.removed,
                    inserted: change.inserted,
                })
                .collect();
            batched.push((uri, changes));
        }
        for (uri, changes) in batched {
            self.lsp.changed(&uri, &changes);
        }
    }

    /// 当前文档中 `typed` 是否会触发补全：字母、数字、下划线，或配置的触发字符。
    pub(in crate::app) fn completion_trigger(&self, typed: char) -> bool {
        let Some(doc) = self.editor.active() else {
            return false;
        };
        let Some(name) = doc.path.as_deref().and_then(Path::file_name) else {
            return false;
        };
        let language = doc.highlighter.language().id;
        let name = name.to_string_lossy();
        let servers = self.lsp.matching(language, &name);
        if servers.is_empty() {
            return false;
        }
        if typed.is_alphanumeric() || typed == '_' {
            return true;
        }
        self.lsp.trigger_characters(&servers).contains(&typed)
    }

    /// 请求补全。`trigger` 是触发它的字符（手动触发时为 `None`）。
    ///
    /// 不满足条件（没有对应的服务器、文件太大、文档不可编辑等）时什么也不做。
    pub(in crate::app) fn request_completion(&mut self, trigger: Option<char>) {
        if self.focus != Focus::Editor || !self.preedit_at(Focus::Editor).is_empty() {
            return;
        }
        // 先把请求要用的值全部取出来，随后才能可变地借用语言服务器的进程池。
        let Some(request) = self.completion_request() else {
            return;
        };
        let issued = self.lsp.complete(CompletionRequest {
            language_id: &request.language,
            file_name: &request.file_name,
            uri: &request.uri,
            root: request.root.as_deref(),
            offset: request.offset,
            text: &request.text,
            size: request.size,
            trigger,
        });
        let Some(seq) = issued else {
            return;
        };
        self.completion.pending = Some(Request {
            seq,
            doc: request.doc,
            offset: request.offset,
            prefix: request.prefix,
            prefix_start: request.prefix_start,
            waiting: request.servers,
            items: Vec::new(),
        });
    }

    /// 收集一次补全请求需要的文档信息；不满足条件时返回 `None`。
    fn completion_request(&self) -> Option<PendingRequest> {
        let doc = self.editor.active()?;
        if !doc.edits_text() || !doc.selection.is_empty() {
            return None;
        }
        if doc.readonly || doc.is_large() || !doc.shows_text() {
            return None;
        }
        let path = doc.path.clone()?;
        let file_name = path.file_name()?.to_string_lossy().into_owned();
        let language = doc.highlighter.language().id;
        let servers = self.lsp.matching(language, &file_name);
        if servers.is_empty() {
            return None;
        }
        let uri = Self::lsp_uri(doc)?;
        let text = doc.text().rope()?.clone();
        let offset = doc.selection.head;
        let (prefix_start, prefix) = completion_prefix(doc, offset);
        Some(PendingRequest {
            doc: doc.id,
            offset,
            prefix_start,
            prefix,
            language: language.to_owned(),
            file_name,
            uri,
            root: self.editor.root().map(Path::to_path_buf),
            text,
            size: doc.text().rope().map_or(0, |rope| rope.len_bytes()) as u64,
            servers,
        })
    }

    /// 收取语言服务器的事件：更新候选列表、请求详情或提示失败。
    pub(in crate::app) fn lsp_events(&mut self) {
        let mut redraw = false;
        while let Some(event) = self.lsp.poll() {
            match event {
                Event::Completion {
                    seq, server, items, ..
                } => {
                    let Some(request) = &mut self.completion.pending else {
                        continue;
                    };
                    if request.seq != seq {
                        continue;
                    }
                    request.waiting.retain(|index| *index != server);
                    request
                        .items
                        .extend(
                            items
                                .into_iter()
                                .enumerate()
                                .map(|(index, item)| Candidate {
                                    server,
                                    index,
                                    item,
                                    resolved: false,
                                }),
                        );
                    if request.waiting.is_empty() {
                        self.finish_completion();
                        redraw = true;
                    }
                }
                Event::Failed {
                    seq,
                    server,
                    message,
                } => {
                    if seq == 0 {
                        // 服务器启动失败：提示一次。
                        if !self.completion.failed.contains(&server) {
                            self.completion.failed.push(server);
                            eprintln!("winc: lsp: {message}");
                            self.flash(t!("lsp-failed", message = message.as_str()));
                        }
                        self.completion.pending = None;
                    }
                }
                Event::TimedOut { seq, server } => {
                    if let Some(request) = &mut self.completion.pending
                        && request.seq == seq
                    {
                        request.waiting.retain(|index| *index != server);
                        if request.waiting.is_empty() {
                            self.finish_completion();
                            redraw = true;
                        }
                    }
                }
                Event::Resolved {
                    seq,
                    server,
                    index,
                    item,
                } => {
                    let Some(open) = &mut self.completion.open else {
                        continue;
                    };
                    if open.seq != seq {
                        continue;
                    }
                    let Some(candidate) = open
                        .items
                        .iter_mut()
                        .find(|candidate| candidate.server == server && candidate.index == index)
                    else {
                        continue;
                    };
                    if let Some(item) = item {
                        if item.detail.is_some() {
                            candidate.item.detail = item.detail;
                        }
                        if item.documentation.is_some() {
                            candidate.item.documentation = item.documentation;
                        }
                        if item.text.is_some() {
                            candidate.item.text = item.text;
                        }
                        if item.edit.is_some() {
                            candidate.item.edit = item.edit;
                        }
                    }
                    candidate.resolved = true;
                    redraw = true;
                }
            }
        }
        if redraw {
            self.request_redraw();
        }
    }

    /// 把请求收到的候选整理成列表：按输入的词筛选、排序。
    fn finish_completion(&mut self) {
        let Some(request) = self.completion.pending.take() else {
            return;
        };
        let Some(doc) = self.editor.active() else {
            return;
        };
        if doc.id != request.doc || doc.selection.head != request.offset {
            return;
        }
        let mut items = request.items;
        select_candidates(&mut items, &request.prefix);
        if items.is_empty() {
            self.completion.open = None;
            return;
        }
        self.completion.open = Some(Open {
            doc: request.doc,
            offset: request.offset,
            range: (request.prefix_start, request.offset),
            items,
            selected: 0,
            first: 0,
            seq: request.seq,
            dismissed: false,
        });
        self.resolve_selected();
        self.request_redraw();
    }

    /// 选中项缺少详情时，按需请求 `completionItem/resolve`。
    pub(in crate::app) fn resolve_selected(&mut self) {
        let Some(open) = &mut self.completion.open else {
            return;
        };
        let Some(candidate) = open.items.get_mut(open.selected) else {
            return;
        };
        if candidate.resolved || candidate.item.documentation.is_some() {
            return;
        }
        let Some(raw) = candidate.item.raw.clone() else {
            return;
        };
        let (server, index, seq) = (candidate.server, candidate.index, open.seq);
        candidate.resolved = true;
        self.lsp.resolve(server, seq, index, raw);
    }

    /// 补全列表打开时接管按键；返回是否已经处理。
    pub(in crate::app) fn completion_key(&mut self, key: &Key) -> bool {
        let m = self.pointer.modifiers;
        let modified = m.control_key() || m.alt_key() || m.super_key();
        let composing = !self.preedit_at(Focus::Editor).is_empty();
        if self.focus != Focus::Editor || composing || modified || !self.vim_typing() {
            return false;
        }
        let Some(open) = &self.completion.open else {
            return false;
        };
        if open.dismissed || open.items.is_empty() {
            return false;
        }
        let n = open.items.len();
        match key {
            Key::Named(NamedKey::ArrowDown | NamedKey::ArrowUp) => {
                let step = if matches!(key, Key::Named(NamedKey::ArrowDown)) {
                    1
                } else {
                    n - 1
                };
                if let Some(open) = &mut self.completion.open {
                    open.selected = (open.selected + step) % n;
                    open.first = open
                        .first
                        .min(open.selected)
                        .max((open.selected + 1).saturating_sub(VISIBLE_ROWS));
                }
                self.resolve_selected();
                self.request_redraw();
                true
            }
            Key::Named(NamedKey::PageDown | NamedKey::PageUp) => {
                let step = if matches!(key, Key::Named(NamedKey::PageDown)) {
                    VISIBLE_ROWS
                } else {
                    n - VISIBLE_ROWS.min(n)
                };
                if let Some(open) = &mut self.completion.open {
                    open.selected = (open.selected + step).min(n - 1);
                    open.first = open
                        .first
                        .min(open.selected)
                        .max((open.selected + 1).saturating_sub(VISIBLE_ROWS));
                }
                self.resolve_selected();
                self.request_redraw();
                true
            }
            Key::Named(NamedKey::Enter | NamedKey::Tab) => {
                let selected = open.selected;
                self.accept_completion(selected);
                true
            }
            Key::Named(NamedKey::Escape) => {
                if let Some(open) = &mut self.completion.open {
                    open.dismissed = true;
                }
                // 还在路上的结果不再需要：到了也按过期丢弃，不会把列表重新弹出来。
                self.completion.pending = None;
                self.request_redraw();
                true
            }
            _ => false,
        }
    }

    /// 插入第 `index` 项候选：替换服务器给出的范围（没有时替换当前输入的词），
    /// 然后收起列表。
    pub(in crate::app) fn accept_completion(&mut self, index: usize) {
        let Some(open) = self.completion.open.take() else {
            return;
        };
        let Some(candidate) = open.items.get(index) else {
            return;
        };
        let text = candidate
            .item
            .text
            .clone()
            .unwrap_or_else(|| candidate.item.label.clone());
        if text.is_empty() {
            return;
        }
        let edit = candidate.item.edit.clone();
        let doc = match self.editor.active_mut() {
            Some(doc) if doc.id == open.doc => doc,
            _ => return,
        };
        let range = match doc.text().rope() {
            Some(rope) => replacement_range(rope, edit.as_ref(), open.range),
            None => open.range,
        };
        doc.selection = Selection::new(range.0, range.1);
        // `Paste` 不会按括号自动配对，也不会再触发新的补全请求。
        self.run(Command::Paste(text));
        self.request_redraw();
    }

    /// 编辑之后更新打开着的列表：按新的词筛选，替换范围跟着光标；词被删光时收起。
    ///
    /// 服务器返回的新结果到达之前，列表先按本地筛选立即响应输入。
    pub(in crate::app) fn completion_after_edit(&mut self, doc: DocumentId) {
        let Some(open) = &self.completion.open else {
            return;
        };
        if open.doc != doc {
            self.completion.open = None;
            return;
        }
        let Some(active) = self.editor.active() else {
            self.completion.open = None;
            return;
        };
        if active.id != doc {
            self.completion.open = None;
            return;
        }
        let offset = active.selection.head;
        let (start, prefix) = completion_prefix(active, offset);
        if prefix.is_empty() {
            self.completion.open = None;
            return;
        }
        let prefix = prefix.to_lowercase();
        let Some(open) = &mut self.completion.open else {
            return;
        };
        open.items.retain(|candidate| {
            candidate
                .item
                .filter_text()
                .to_lowercase()
                .starts_with(&prefix)
        });
        open.offset = offset;
        open.range = (start, offset);
        open.selected = open.selected.min(open.items.len().saturating_sub(1));
        if open.items.is_empty() {
            // 没有匹配：收起，等服务器对新输入的结果。
            self.completion.open = None;
        }
    }

    /// 光标移动、换文档或按 Esc 之后，列表不再挂在原处：收起。
    pub(in crate::app) fn close_completion(&mut self) {
        if self.completion.open.take().is_some() {
            self.request_redraw();
        }
        self.completion.pending = None;
    }
}

/// 一次补全请求所需要的文档信息（借用结束后交给 [`App::lsp`]）。
struct PendingRequest {
    doc: DocumentId,
    offset: usize,
    prefix_start: usize,
    prefix: String,
    language: String,
    file_name: String,
    uri: String,
    root: Option<PathBuf>,
    text: ropey::Rope,
    size: u64,
    servers: Vec<usize>,
}

/// 按输入的词筛选候选（不区分大小写，匹配 `filterText` 的开头），按服务器给出的排序文字
/// 排序，最多留 [`MAX_ITEMS`] 条。`prefix` 为空时保留全部。
fn select_candidates(items: &mut Vec<Candidate>, prefix: &str) {
    let prefix = prefix.to_lowercase();
    items.retain(|candidate| {
        prefix.is_empty()
            || candidate
                .item
                .filter_text()
                .to_lowercase()
                .starts_with(&prefix)
    });
    items.sort_by(|a, b| {
        let key = |candidate: &Candidate| {
            (
                candidate
                    .item
                    .sort_text
                    .clone()
                    .unwrap_or_else(|| candidate.item.label.clone()),
                candidate.item.label.clone(),
            )
        };
        key(a).cmp(&key(b))
    });
    items.truncate(MAX_ITEMS);
}

/// 返回补全项要替换的范围（`char` 偏移）：优先用服务器给出的 `textEdit`（UTF-16 行列换算到
/// 当前文本），没有时用本地计算的词语范围 `fallback`。
fn replacement_range(
    rope: &ropey::Rope,
    edit: Option<&winc_lsp::TextEdit>,
    fallback: (usize, usize),
) -> (usize, usize) {
    match edit {
        Some(edit) => {
            let start = winc_lsp::position_to_offset(rope, edit.start.0, edit.start.1);
            let end = winc_lsp::position_to_offset(rope, edit.end.0, edit.end.1);
            (start.min(end), start.max(end))
        }
        None => fallback,
    }
}

/// 返回光标所在的词（`char` 偏移的起点和内容）。
///
/// 词由当前语言决定：字母、数字、下划线。
fn completion_prefix(doc: &winc_editor::Document, offset: usize) -> (usize, String) {
    let text = doc.text();
    let line = text.line_of(offset);
    let start = text.line_start(line);
    let mut at = offset;
    while at > start {
        let Some(c) = text.char_at(at - 1) else {
            break;
        };
        if c.is_alphanumeric() || c == '_' {
            at -= 1;
        } else {
            break;
        }
    }
    (at, text.substring(at, offset))
}

#[cfg(test)]
mod tests {
    use super::*;
    use winc_editor::DocumentId;

    fn candidate(label: &str, sort: Option<&str>, filter: Option<&str>) -> Candidate {
        Candidate {
            server: 0,
            index: 0,
            item: CompletionItem {
                label: label.to_owned(),
                detail: None,
                documentation: None,
                filter_text: filter.map(str::to_owned),
                sort_text: sort.map(str::to_owned),
                text: None,
                edit: None,
                kind: None,
                label_details: None,
                raw: None,
            },
            resolved: false,
        }
    }

    #[test]
    fn prefix_is_the_word_before_the_caret() {
        let doc = winc_editor::Document::from_text(DocumentId(1), "fn 名前() {}\nx");
        let (start, prefix) = completion_prefix(&doc, 5);
        assert_eq!(prefix, "名前");
        assert_eq!(start, 3);
        // 词的前面是空白：空词。
        let (start, prefix) = completion_prefix(&doc, 3);
        assert_eq!(prefix, "");
        assert_eq!(start, 3);
    }

    #[test]
    fn filter_is_case_insensitive_on_filter_text() {
        let mut items = vec![
            candidate("Foo", None, None),
            candidate("bar", None, None),
            candidate("baz", None, Some("BarExtra")),
        ];
        select_candidates(&mut items, "ba");
        let labels: Vec<&str> = items.iter().map(|c| c.item.label.as_str()).collect();
        assert_eq!(labels, ["bar", "baz"]);
    }

    #[test]
    fn sorted_by_sort_text_then_label() {
        let mut items = vec![
            candidate("zeta", Some("2"), None),
            candidate("alpha", Some("1"), None),
            candidate("beta", Some("1"), None),
        ];
        select_candidates(&mut items, "");
        let labels: Vec<&str> = items.iter().map(|c| c.item.label.as_str()).collect();
        assert_eq!(labels, ["alpha", "beta", "zeta"]);
    }

    #[test]
    fn text_edit_range_is_converted_with_utf16_columns() {
        // 第二行「😀」占 2 个 UTF-16 码元；`character` 为 5 指向 `x` 之后。
        let rope = ropey::Rope::from_str("ab\n😀x\n");
        let edit = winc_lsp::TextEdit {
            start: (1, 2),
            end: (1, 3),
            new_text: String::new(),
        };
        let (start, end) = replacement_range(&rope, Some(&edit), (0, 0));
        assert_eq!((start, end), (4, 5));
        // 没有 `textEdit` 时用本地范围。
        assert_eq!(replacement_range(&rope, None, (1, 2)), (1, 2));
    }
}
