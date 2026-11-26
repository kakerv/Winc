//! 协议中用到的数据的宽容解析：能力声明和补全项。
//!
//! 不同语言服务器的可选字段、联合类型差异很大（`CompletionResponse` 既可能是数组也可能是
//! `CompletionList`），解析一律「读得懂就用，读不懂就用默认值」，绝不让一个非标准字段导致
//! 整个编辑器线程 panic。

use winc_config::Json;

/// 文档同步方式，取自 `InitializeResult.capabilities.textDocumentSync`。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SyncKind {
    /// 服务器没有声明同步方式：不同步。
    #[default]
    None,
    /// 全量同步：每次发送整个文档。
    Full,
    /// 增量同步：每次发送若干处替换的范围和文本。
    Incremental,
}

/// 服务器在 `initialize` 应答中声明、补全用到的能力。
#[derive(Debug, Clone, Default)]
pub struct ServerCapabilities {
    /// 同步方式。
    pub sync: SyncKind,
    /// 是否支持方法补全。
    pub completion: bool,
    /// 是否支持 `completionItem/resolve`（延迟加载详情）。
    pub resolve: bool,
    /// 服务器建议的补全触发字符。
    pub trigger_characters: Vec<String>,
}

/// 解析 `initialize` 应答的 `capabilities`，缺失或类型不符时取默认值。
pub(crate) fn capabilities(result: &Json) -> ServerCapabilities {
    let Some(caps) = result.as_object().and_then(|r| r.get("capabilities")) else {
        return ServerCapabilities::default();
    };
    let caps = caps.as_object();

    let sync = caps
        .and_then(|c| c.get("textDocumentSync"))
        .map_or(SyncKind::None, |value| match value {
            Json::Number(n) => match *n as i64 {
                1 => SyncKind::Full,
                2 => SyncKind::Incremental,
                _ => SyncKind::None,
            },
            Json::Object(_) => {
                let change = value
                    .as_object()
                    .and_then(|o| o.get("change"))
                    .and_then(Json::as_number)
                    .unwrap_or(0.0) as i64;
                match change {
                    1 => SyncKind::Full,
                    2 => SyncKind::Incremental,
                    _ => SyncKind::None,
                }
            }
            _ => SyncKind::None,
        });

    let provider = caps.and_then(|c| c.get("completionProvider"));
    let completion = provider.is_some();

    let (resolve, trigger_characters) = match provider {
        Some(Json::Object(p)) => {
            let resolve = p.get("resolveProvider").and_then(Json::as_bool) == Some(true);
            let triggers = p
                .get("triggerCharacters")
                .and_then(Json::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Json::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            (resolve, triggers)
        }
        Some(_) => (false, Vec::new()),
        None => (false, Vec::new()),
    };
    ServerCapabilities {
        sync,
        completion,
        resolve,
        trigger_characters,
    }
}

/// 补全项文字中的插入方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InsertFormat {
    /// 纯文本，原样插入。
    Plain,
    /// 代码片段：含 `$1`、`${1:参数}` 等占位符，插入前要剥掉。
    Snippet,
}

/// 补全项要替换的范围：LSP 的 UTF-16 行列，左闭右开。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextEdit {
    /// 起点（行，UTF-16 列）。
    pub start: (usize, usize),
    /// 终点（行，UTF-16 列）。
    pub end: (usize, usize),
    /// 替换成的文字。
    pub new_text: String,
}

/// 一条补全项，只保留插入和显示所需的字段。
#[derive(Debug, Clone)]
pub struct CompletionItem {
    /// 显示的文字。
    pub label: String,
    /// 右侧的简短说明（函数签名等）。
    pub detail: Option<String>,
    /// 文档说明。
    pub documentation: Option<String>,
    /// 筛选用的文字；没写时用 [`Self::label`]。
    pub filter_text: Option<String>,
    /// 排序用的文字。
    pub sort_text: Option<String>,
    /// 要插入的文字（`textEdit` 或 `insertText`，都已剥掉 Snippet 占位符）；都未提供时为 `None`，
    /// 插入 [`Self::label`]。
    pub text: Option<String>,
    /// 要替换的范围；为 `None` 时在光标处插入。
    pub edit: Option<TextEdit>,
    /// 补全项的类别编号（`CompletionItemKind`），用于显示图标和排序。
    pub kind: Option<u32>,
    /// `label` 之后、`detail` 之前的附加信息（如函数参数列表）。
    pub label_details: Option<String>,
    /// 服务器原始条目，`completionItem/resolve` 时原样回传；不支持 `resolve` 时为 `None`。
    pub raw: Option<Json>,
}

impl CompletionItem {
    /// 返回用于筛选的文字。
    pub fn filter_text(&self) -> &str {
        self.filter_text.as_deref().unwrap_or(&self.label)
    }
}

/// 解析 `textDocument/completion` 的应答，返回补全项和服务器是否表示列表不完整。
///
/// 应答可以是数组，也可以是 `{ isIncomplete, items }`；无法理解时返回空列表。
pub(crate) fn completion_response(result: &Json, resolve: bool) -> (Vec<CompletionItem>, bool) {
    let (items, incomplete) = match result {
        Json::Array(items) => (items.as_slice(), false),
        Json::Object(map) => {
            let items = map
                .get("items")
                .and_then(Json::as_array)
                .unwrap_or_default();
            let incomplete = map.get("isIncomplete").and_then(Json::as_bool) == Some(true);
            (items, incomplete)
        }
        _ => return (Vec::new(), false),
    };
    let items = items
        .iter()
        .filter_map(|item| completion_item(item, resolve))
        .collect();
    (items, incomplete)
}

/// 解析一条补全项；没有 `label` 的条目丢弃。
fn completion_item(value: &Json, resolve: bool) -> Option<CompletionItem> {
    let map = value.as_object()?;
    let label = map.get("label").and_then(Json::as_str)?.to_owned();
    let insert_format = match map
        .get("insertTextFormat")
        .and_then(Json::as_number)
        .unwrap_or(1.0) as i64
    {
        2 => InsertFormat::Snippet,
        _ => InsertFormat::Plain,
    };
    // 插入方式（`textEdit` → `insertText` → `label`）与替换范围。
    let (edit, text) = match text_edit(map.get("textEdit")) {
        Some(edit) => {
            let text = clean(edit.new_text, insert_format);
            (
                Some(TextEdit {
                    new_text: text.clone(),
                    ..edit
                }),
                Some(text),
            )
        }
        None => {
            let text = map.get("insertText").and_then(Json::as_str);
            let text = text.map(|text| clean(text.to_owned(), insert_format));
            (None, text)
        }
    };
    let documentation = map.get("documentation").and_then(|doc| match doc {
        Json::String(text) => Some(text.clone()),
        Json::Object(object) => Some(object.get("value").and_then(Json::as_str)?.to_owned()),
        _ => None,
    });
    Some(CompletionItem {
        label,
        detail: map.get("detail").and_then(Json::as_str).map(str::to_owned),
        documentation,
        filter_text: map
            .get("filterText")
            .and_then(Json::as_str)
            .map(str::to_owned),
        sort_text: map
            .get("sortText")
            .and_then(Json::as_str)
            .map(str::to_owned),
        text,
        edit,
        kind: map
            .get("kind")
            .and_then(Json::as_number)
            .map(|kind| kind as u32),
        label_details: map
            .get("labelDetails")
            .and_then(Json::as_object)
            .and_then(|details| details.get("detail"))
            .and_then(Json::as_str)
            .map(str::to_owned),
        raw: resolve.then(|| value.clone()),
    })
}

/// 按插入格式处理文字：代码片段剥掉占位符。
fn clean(text: String, format: InsertFormat) -> String {
    match format {
        InsertFormat::Plain => text,
        InsertFormat::Snippet => crate::snippet::strip(&text),
    }
}

/// 解析 `textEdit`：普通 `{ range, newText }`，或 `InsertReplaceEdit` 的 `{ insert, replace, newText }`。
///
/// 插入方式下继续输入时编辑器还会继续筛选，替换范围取 `insert` 的一侧。
fn text_edit(value: Option<&Json>) -> Option<TextEdit> {
    let map = value?.as_object()?;
    let new_text = map.get("newText").and_then(Json::as_str)?.to_owned();
    let range = map
        .get("insert")
        .or_else(|| map.get("range"))
        .or_else(|| map.get("replace"))?;
    let (start, end) = parse_range(range)?;
    Some(TextEdit {
        start,
        end,
        new_text,
    })
}

/// 解析 `Range { start: {line, character}, end: … }`。
fn parse_range(value: &Json) -> Option<((usize, usize), (usize, usize))> {
    let map = value.as_object()?;
    let start = parse_position(map.get("start")?)?;
    let end = parse_position(map.get("end")?)?;
    Some((start, end))
}

/// 解析 `Position { line, character }`，负数按 0 处理。
fn parse_position(value: &Json) -> Option<(usize, usize)> {
    let map = value.as_object()?;
    let line = map.get("line").and_then(Json::as_number)?;
    let character = map.get("character").and_then(Json::as_number)?;
    Some((line.max(0.0) as usize, character.max(0.0) as usize))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_capabilities() {
        let result = Json::parse(
            r#"{"capabilities":{"textDocumentSync":2,"completionProvider":{"triggerCharacters":[".","::"],"resolveProvider":true}}}"#,
        )
        .unwrap();
        let caps = capabilities(&result);
        assert_eq!(caps.sync, SyncKind::Incremental);
        assert!(caps.completion);
        assert!(caps.resolve);
        assert_eq!(caps.trigger_characters, [".", "::"]);
    }

    #[test]
    fn parses_object_sync_and_missing_fields() {
        let result =
            Json::parse(r#"{"capabilities":{"textDocumentSync":{"change":1,"openClose":true}}}"#)
                .unwrap();
        let caps = capabilities(&result);
        assert_eq!(caps.sync, SyncKind::Full);
        assert!(!caps.completion);
    }

    #[test]
    fn parses_array_and_list_responses() {
        let array =
            Json::parse(r#"[{"label":"foo"},{"label":"bar","detail":"fn bar()"}]"#).unwrap();
        let (items, incomplete) = completion_response(&array, false);
        assert_eq!(items.len(), 2);
        assert!(!incomplete);
        assert_eq!(items[1].detail.as_deref(), Some("fn bar()"));

        let list = Json::parse(
            r#"{"isIncomplete":true,"items":[{"label":"x","insertText":"x1","filterText":"x"}]}"#,
        )
        .unwrap();
        let (items, incomplete) = completion_response(&list, false);
        assert!(incomplete);
        assert_eq!(items[0].text.as_deref(), Some("x1"));
        assert_eq!(items[0].filter_text(), "x");
    }

    #[test]
    fn text_edit_takes_precedence_and_strips_snippets() {
        let response = Json::parse(
            r#"[{"label":"len","insertText":"wrong","insertTextFormat":2,"textEdit":{"range":{"start":{"line":2,"character":3},"end":{"line":2,"character":5}},"newText":"len(${1:self})"}}]"#,
        )
        .unwrap();
        let (items, _) = completion_response(&response, true);
        let item = &items[0];
        assert_eq!(item.text.as_deref(), Some("len(self)"));
        let edit = item.edit.clone().unwrap();
        assert_eq!(edit.start, (2, 3));
        assert_eq!(edit.end, (2, 5));
        assert!(item.raw.is_some());
    }

    #[test]
    fn insert_replace_edit_uses_insert_range() {
        let response = Json::parse(
            r#"[{"label":"f","textEdit":{"insert":{"start":{"line":0,"character":1},"end":{"line":0,"character":2}},"replace":{"start":{"line":0,"character":0},"end":{"line":0,"character":2}},"newText":"foo"}}]"#,
        )
        .unwrap();
        let (items, _) = completion_response(&response, false);
        let edit = items[0].edit.clone().unwrap();
        assert_eq!(edit.start, (0, 1));
        assert_eq!(edit.end, (0, 2));
    }

    #[test]
    fn malformed_items_are_skipped() {
        let response = Json::parse(r#"[{"detail":"no label"},3,"x",{"label":"ok"}]"#).unwrap();
        let (items, _) = completion_response(&response, false);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].label, "ok");
        // 无法理解的应答是空列表，而不是 panic。
        let (items, _) = completion_response(&Json::String("nonsense".to_owned()), false);
        assert!(items.is_empty());
    }

    #[test]
    fn documentation_string_or_markup() {
        let response = Json::parse(
            r#"[{"label":"a","documentation":"plain"},{"label":"b","documentation":{"kind":"markdown","value":"**b**"}}]"#,
        )
        .unwrap();
        let (items, _) = completion_response(&response, false);
        assert_eq!(items[0].documentation.as_deref(), Some("plain"));
        assert_eq!(items[1].documentation.as_deref(), Some("**b**"));
    }
}
