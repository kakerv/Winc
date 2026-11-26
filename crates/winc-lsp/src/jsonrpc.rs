//! JSON-RPC 消息的读写：`Content-Length` 帧、消息分类和各类消息的构造。

use std::io::{self, BufRead, Write};

use winc_config::Json;

/// 单条消息允许的最大字节数（64 MiB）：防止服务器返回的畸形长度让进程耗尽内存。
pub(crate) const MAX_MESSAGE: usize = 64 << 20;

/// 从服务器收到的消息。
pub(crate) enum Incoming {
    /// 对客户端请求的应答；`id` 对应请求中的编号。
    Response { id: i64, body: ResponseBody },
    /// 服务器主动发来的请求，需要回包（否则服务器会一直等待）。
    Request {
        id: Json,
        method: String,
        params: Json,
    },
    /// 服务器发来的通知，不需要回包（日志、进度、诊断等，目前不需要处理内容）。
    Notification,
}

/// 应答的内容。
pub(crate) enum ResponseBody {
    /// 成功的结果。
    Ok(Json),
    /// 服务器报告的错误码和消息。
    Err { code: i64, message: String },
}

/// 读取一条消息；连接正常结束时返回 `Ok(None)`。
///
/// 帧格式：若干 `头名: 值\r\n` 头行，空行，然后是 `Content-Length` 字节的 JSON 正文。
/// 头名大小写不敏感；其余头（`Content-Type` 等）忽略。
pub(crate) fn read_message(reader: &mut impl BufRead) -> io::Result<Option<Json>> {
    let mut length = None;
    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line)?;
        if read == 0 {
            return Ok(None);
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
    let Some(length) = length else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "缺少 Content-Length 头",
        ));
    };
    if length > MAX_MESSAGE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "消息超过长度上限",
        ));
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    // 服务器返回的 JSON 无法理解时当作空消息丢弃，不让整条连接失效。
    Ok(Json::parse(std::str::from_utf8(&body).unwrap_or_default()))
}

/// 把一条消息编码为 `Content-Length` 帧并写出，随后刷新缓冲区。
pub(crate) fn write_message(writer: &mut impl Write, message: &Json) -> io::Result<()> {
    let body = message.compact();
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(body.as_bytes())?;
    writer.flush()
}

/// 把一条收到的 JSON 消息分类；既不是应答、请求也不是通知时返回 `None`。
pub(crate) fn classify(value: Json) -> Option<Incoming> {
    let Json::Object(map) = &value else {
        return None;
    };
    let method = map.get("method").and_then(Json::as_str);
    let id = map.get("id");
    match (method, id) {
        // 有 method 和 id：服务器发来的请求。
        (Some(method), Some(id)) => Some(Incoming::Request {
            id: id.clone(),
            method: method.to_owned(),
            params: map.get("params").cloned().unwrap_or(Json::Null),
        }),
        // 只有 method：通知。
        (Some(_), None) => Some(Incoming::Notification),
        // 只有 id 和 result 或 error：应答。
        (None, Some(id)) => {
            let id = id.as_number()? as i64;
            let body = match map.get("error") {
                Some(Json::Object(error)) => ResponseBody::Err {
                    code: error.get("code").and_then(Json::as_number).unwrap_or(0.0) as i64,
                    message: error
                        .get("message")
                        .and_then(Json::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                },
                _ => ResponseBody::Ok(map.get("result").cloned().unwrap_or(Json::Null)),
            };
            Some(Incoming::Response { id, body })
        }
        (None, None) => None,
    }
}

/// 构造一条请求消息。
pub(crate) fn request(id: i64, method: &str, params: Json) -> Json {
    Json::object([
        ("jsonrpc", Json::String("2.0".to_owned())),
        ("id", Json::Number(id as f64)),
        ("method", Json::String(method.to_owned())),
        ("params", params),
    ])
}

/// 构造一条通知消息。
pub(crate) fn notification(method: &str, params: Json) -> Json {
    Json::object([
        ("jsonrpc", Json::String("2.0".to_owned())),
        ("method", Json::String(method.to_owned())),
        ("params", params),
    ])
}

/// 构造一条成功的应答；`id` 原样回传（服务器发来的编号可能是字符串）。
pub(crate) fn response_ok(id: &Json, result: Json) -> Json {
    Json::object([
        ("jsonrpc", Json::String("2.0".to_owned())),
        ("id", id.clone()),
        ("result", result),
    ])
}

/// 构造一条错误的应答，`code` 取 JSON-RPC 的标准错误码。
pub(crate) fn response_err(id: &Json, code: i64, message: &str) -> Json {
    Json::object([
        ("jsonrpc", Json::String("2.0".to_owned())),
        ("id", id.clone()),
        (
            "error",
            Json::object([
                ("code", Json::Number(code as f64)),
                ("message", Json::String(message.to_owned())),
            ]),
        ),
    ])
}

/// 回给服务器请求的默认应答：
///
/// - `workspace/configuration`：按 `items` 的个数回一串 `null`（服务器按默认值处理）；
/// - `client/registerCapability`、`window/workDoneProgress/create` 等：回 `null`；
/// - 其余：`MethodNotFound`，让服务器知道我们不支持，而不是一直等待。
pub(crate) fn default_reply(id: &Json, method: &str, params: &Json) -> Json {
    /// JSON-RPC 的 `MethodNotFound` 错误码。
    const METHOD_NOT_FOUND: i64 = -32601;
    match method {
        "workspace/configuration" => {
            let count = params
                .as_object()
                .and_then(|p| p.get("items"))
                .and_then(Json::as_array)
                .map_or(0, <[Json]>::len);
            response_ok(id, Json::Array(vec![Json::Null; count]))
        }
        "client/registerCapability"
        | "client/unregisterCapability"
        | "window/workDoneProgress/create"
        | "window/showMessageRequest"
        | "workspace/codeLens/refresh"
        | "workspace/inlayHint/refresh"
        | "workspace/semanticTokens/refresh"
        | "workspace/diagnostic/refresh" => response_ok(id, Json::Null),
        _ => response_err(id, METHOD_NOT_FOUND, "method not supported"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_roundtrip() {
        let message = response_ok(&Json::Number(7.0), Json::Null);
        let mut buffer = Vec::new();
        write_message(&mut buffer, &message).unwrap();
        let text = String::from_utf8(buffer.clone()).unwrap();
        assert!(text.starts_with("Content-Length: "));
        let mut reader = io::Cursor::new(buffer);
        let parsed = read_message(&mut reader).unwrap().unwrap();
        match classify(parsed) {
            Some(Incoming::Response { id, .. }) => assert_eq!(id, 7),
            _ => panic!("应当解析为应答"),
        }
    }

    #[test]
    fn reads_with_extra_headers_and_crlf() {
        let body = r#"{"jsonrpc":"2.0","id":1,"result":null}"#;
        let frame = format!(
            "Content-Type: application/vscode-jsonrpc; charset=utf-8\r\nContent-LENGTH: {}\r\n\r\n{body}",
            body.len()
        );
        let mut reader = io::Cursor::new(frame.into_bytes());
        let value = read_message(&mut reader).unwrap().unwrap();
        match classify(value) {
            Some(Incoming::Response { id, .. }) => assert_eq!(id, 1),
            _ => panic!("应当解析为应答"),
        }
    }

    #[test]
    fn classifies_server_request_and_notification() {
        let request = Json::parse(r#"{"jsonrpc":"2.0","id":"abc","method":"workspace/configuration","params":{"items":[{},{}]}}"#).unwrap();
        let Some(Incoming::Request { id, method, params }) = classify(request) else {
            panic!("应当解析为请求");
        };
        assert_eq!(method, "workspace/configuration");
        let reply = default_reply(&id, &method, &params);
        assert_eq!(
            reply.as_object().unwrap().get("result").unwrap(),
            &Json::Array(vec![Json::Null; 2])
        );

        let notification =
            Json::parse(r#"{"jsonrpc":"2.0","method":"window/logMessage","params":{}}"#).unwrap();
        assert!(matches!(
            classify(notification),
            Some(Incoming::Notification)
        ));
    }

    #[test]
    fn answers_unknown_requests_with_method_not_found() {
        let id = Json::Number(3.0);
        let reply = default_reply(&id, "unknown/method", &Json::Null);
        let error = reply
            .as_object()
            .unwrap()
            .get("error")
            .unwrap()
            .as_object()
            .unwrap();
        assert_eq!(error.get("code").unwrap().as_number(), Some(-32601.0));
    }

    #[test]
    fn rejects_missing_or_oversized_length() {
        let mut reader = io::Cursor::new(b"Content-Type: x\r\n\r\n".to_vec());
        assert!(read_message(&mut reader).is_err());
        let mut reader = io::Cursor::new(b"Content-Length: 999999999999\r\n\r\n".to_vec());
        assert!(read_message(&mut reader).is_err());
    }

    #[test]
    fn eof_returns_none() {
        let mut reader = io::Cursor::new(Vec::new());
        assert!(read_message(&mut reader).unwrap().is_none());
    }
}
