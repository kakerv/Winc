//! 测试用的假语言服务器（`cargo test -p winc-lsp --features test-server` 时构建）。
//!
//! 只实现补全需要的协议子集，行为的开关通过环境变量控制：
//! - `WINC_FAKE_DELAY`：补全应答延迟的毫秒数（测竞态丢弃）；
//! - `WINC_FAKE_HANG`：设为非空时不回应补全请求（测超时）。
//!
//! 补全项只有一个：`label` 是服务器镜像的文档全文，`insertText` 与之一致。这样客户端测试
//! 可以直接比较 `label` 和期望的文本，验证 `didOpen`/`didChange` 的增量同步和 UTF-16 坐标。

use std::collections::BTreeMap;
use std::io::{self, BufRead, Write};
use std::time::Duration;

use winc_config::Json;

fn main() {
    let stdin = io::stdin();
    let mut reader = stdin.lock();
    let mut out = io::stdout();
    let mut docs: BTreeMap<String, Vec<char>> = BTreeMap::new();
    let mut registered = false;

    while let Some(message) = read_message(&mut reader) {
        let Some(map) = message.as_object() else {
            continue;
        };
        let Some(method) = map.get("method").and_then(Json::as_str) else {
            // 应答：记录服务器请求是否被客户端回复。
            if map.get("id").and_then(Json::as_number) == Some(1000.0) {
                registered = true;
            }
            continue;
        };
        let params = map.get("params").cloned().unwrap_or(Json::Null);
        match method {
            "initialize" => {
                // 服务器主动发一个请求：客户端必须回包，否则这里会一直等（它仍会先回答）。
                write(
                    &mut out,
                    &Json::object([
                        ("jsonrpc", Json::String("2.0".to_owned())),
                        ("id", Json::Number(1000.0)),
                        (
                            "method",
                            Json::String("client/registerCapability".to_owned()),
                        ),
                        (
                            "params",
                            Json::object([("registrations", Json::Array(Vec::new()))]),
                        ),
                    ]),
                );
                let caps = Json::object([
                    (
                        "capabilities",
                        Json::object([
                            ("textDocumentSync", Json::Number(2.0)),
                            (
                                "completionProvider",
                                Json::object([
                                    (
                                        "triggerCharacters",
                                        Json::Array(vec![Json::String(".".to_owned())]),
                                    ),
                                    ("resolveProvider", Json::Bool(true)),
                                ]),
                            ),
                        ]),
                    ),
                    (
                        "serverInfo",
                        Json::object([("name", Json::String("fake".to_owned()))]),
                    ),
                ]);
                respond(&mut out, map.get("id"), caps);
            }
            "textDocument/didOpen" => {
                if let Some(doc) = params.as_object().and_then(|p| p.get("textDocument"))
                    && let Some(doc) = doc.as_object()
                    && let (Some(uri), Some(text)) = (
                        doc.get("uri").and_then(Json::as_str),
                        doc.get("text").and_then(Json::as_str),
                    )
                {
                    docs.insert(uri.to_owned(), text.chars().collect());
                }
            }
            "textDocument/didChange" => {
                let Some(doc) = params.as_object().and_then(|p| p.get("textDocument")) else {
                    continue;
                };
                let Some(uri) = doc
                    .as_object()
                    .and_then(|d| d.get("uri"))
                    .and_then(Json::as_str)
                else {
                    continue;
                };
                let Some(changes) = params
                    .as_object()
                    .and_then(|p| p.get("contentChanges"))
                    .and_then(Json::as_array)
                else {
                    continue;
                };
                let Some(text) = docs.get_mut(uri) else {
                    continue;
                };
                for change in changes {
                    let Some(change) = change.as_object() else {
                        continue;
                    };
                    let Some(new_text) = change.get("text").and_then(Json::as_str) else {
                        continue;
                    };
                    match change.get("range").and_then(Json::as_object) {
                        Some(range) => {
                            let Some((start, end)) = range_pair(range) else {
                                continue;
                            };
                            let from = index_of(text, start);
                            let to = index_of(text, end);
                            text.splice(from..to.max(from), new_text.chars());
                        }
                        // 全量同步：整篇替换。
                        None => *text = new_text.chars().collect(),
                    }
                }
            }
            "textDocument/completion" => {
                if std::env::var_os("WINC_FAKE_HANG").is_some() {
                    continue;
                }
                if let Some(ms) = std::env::var("WINC_FAKE_DELAY")
                    .ok()
                    .and_then(|value| value.parse::<u64>().ok())
                {
                    std::thread::sleep(Duration::from_millis(ms));
                }
                let uri = params
                    .as_object()
                    .and_then(|p| p.get("textDocument"))
                    .and_then(Json::as_object)
                    .and_then(|d| d.get("uri"))
                    .and_then(Json::as_str);
                let position = params
                    .as_object()
                    .and_then(|p| p.get("position"))
                    .and_then(Json::as_object)
                    .map(|p| {
                        format!(
                            "{}:{}",
                            p.get("line").and_then(Json::as_number).unwrap_or(0.0) as usize,
                            p.get("character").and_then(Json::as_number).unwrap_or(0.0) as usize
                        )
                    })
                    .unwrap_or_else(|| "?".to_owned());
                let text: String = uri
                    .and_then(|uri| docs.get(uri))
                    .map(|chars| chars.iter().collect())
                    .unwrap_or_default();
                let label = if registered {
                    text
                } else {
                    format!("{text}!unanswered")
                };
                // 行:列 附在后面：测试据此区分不同位置的请求。
                let label = format!("{label} @{position}");
                respond(
                    &mut out,
                    map.get("id"),
                    Json::Array(vec![Json::object([
                        ("label", Json::String(label.clone())),
                        ("insertText", Json::String(label)),
                    ])]),
                );
            }
            "completionItem/resolve" => {
                let mut item = params.clone();
                if let Json::Object(map) = &mut item {
                    map.insert("detail".to_owned(), Json::String("resolved".to_owned()));
                }
                respond(&mut out, map.get("id"), item);
            }
            "shutdown" => respond(&mut out, map.get("id"), Json::Null),
            "exit" => break,
            _ => {}
        }
    }
}

/// 应答一条请求。
fn respond(out: &mut io::Stdout, id: Option<&Json>, result: Json) {
    let Some(id) = id else {
        return;
    };
    write(
        out,
        &Json::object([
            ("jsonrpc", Json::String("2.0".to_owned())),
            ("id", id.clone()),
            ("result", result),
        ]),
    );
}

/// 读取一条 `Content-Length` 帧；连接结束时返回 `None`。
fn read_message(reader: &mut impl BufRead) -> Option<Json> {
    let mut length = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("Content-Length")
        {
            length = value.trim().parse::<usize>().ok();
        }
    }
    let mut body = vec![0; length?];
    reader.read_exact(&mut body).ok()?;
    Json::parse(std::str::from_utf8(&body).ok()?)
}

/// 写出一条消息。
fn write(out: &mut io::Stdout, message: &Json) {
    let body = message.compact();
    let _ = write!(out, "Content-Length: {}\r\n\r\n{body}", body.len());
    let _ = out.flush();
}

/// 取 `{start: {line, character}, end: …}` 的两个位置。
fn range_pair(range: &BTreeMap<String, Json>) -> Option<((usize, usize), (usize, usize))> {
    let position = |key: &str| -> Option<(usize, usize)> {
        let value = range.get(key)?.as_object()?;
        Some((
            value.get("line")?.as_number()? as usize,
            value.get("character")?.as_number()? as usize,
        ))
    };
    Some((position("start")?, position("end")?))
}

/// 把（行，UTF-16 列）换算为 `text` 中的字符下标（用独立于客户端的实现交叉验证坐标）。
fn index_of(text: &[char], (line, character): (usize, usize)) -> usize {
    let mut at = 0;
    let mut current = 0;
    while current < line && at < text.len() {
        if text[at] == '\n' {
            current += 1;
        }
        at += 1;
    }
    let mut units = 0;
    while at < text.len() && units < character && text[at] != '\n' {
        units += text[at].len_utf16();
        at += 1;
    }
    at
}
