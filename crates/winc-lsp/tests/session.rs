//! 端到端测试：用测试专用的假语言服务器（`src/bin/fake_server.rs`）验证会话。
//!
//! 只在 `cargo test -p winc-lsp --features test-server` 下运行：没有构建假服务器时
//! （默认的 `cargo test`）整个文件跳过。

use std::time::{Duration, Instant};

use ropey::Rope;
use winc_lsp::{Event, Host, LspSettings, ServerSpec, SyncChange};

/// 假服务器的路径；没有用 `--features test-server` 构建时为 `None`。
fn fake_server() -> Option<&'static str> {
    option_env!("CARGO_BIN_EXE_winc-lsp-fake-server")
}

fn settings(env: &[(&str, &str)], timeout: Duration) -> Option<LspSettings> {
    Some(LspSettings {
        enabled: true,
        max_file_size: 4 << 20,
        timeout,
        servers: vec![ServerSpec {
            name: "fake".to_owned(),
            languages: vec!["text".to_owned()],
            extensions: Vec::new(),
            command: fake_server()?.to_owned(),
            args: Vec::new(),
            env: env
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
            initialization_options: None,
            trigger_characters: vec![".".to_owned()],
            max_file_size: None,
        }],
    })
}

/// 等待一个满足条件的事件；超时则失败。
fn wait(host: &mut Host, what: &str, matches: impl Fn(&Event) -> bool) -> Event {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(event) = host.poll()
            && matches(&event)
        {
            return event;
        }
        assert!(Instant::now() < deadline, "等待 {what} 超时");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn complete(host: &mut Host, text: &Rope, offset: usize) -> u64 {
    host.complete(winc_lsp::CompletionRequest {
        language_id: "text",
        file_name: "a.txt",
        uri: "file:///tmp/winc-lsp-test.txt",
        root: None,
        offset,
        text,
        size: text.len_bytes() as u64,
        trigger: None,
    })
    .expect("应当发出补全请求")
}

#[test]
fn completion_sees_the_document_through_incremental_sync() {
    let Some(settings) = settings(&[], Duration::from_secs(2)) else {
        return;
    };
    let mut host = Host::new(settings);
    let text = Rope::from_str("fn main() {\n    let x = 1;\n}\n");
    let end = text.len_chars();

    // 第一次请求：同时完成 initialize 与 didOpen。服务器先发来一个请求
    // （`client/registerCapability`），再发一次请求确认它收到了回包。
    complete(&mut host, &text, end);
    wait(&mut host, "第一次补全", |event| {
        matches!(event, Event::Completion { .. })
    });
    let seq = complete(&mut host, &text, end);
    let Event::Completion {
        seq: got, items, ..
    } = wait(
        &mut host,
        "第二次补全",
        |event| matches!(event, Event::Completion { seq: got, .. } if *got == seq),
    )
    else {
        unreachable!()
    };
    assert_eq!(got, seq);
    assert_eq!(
        items[0].label, "fn main() {\n    let x = 1;\n}\n @3:0",
        "服务器应当看到完整文档并对客户端的请求回过包"
    );

    // 增量同步：把 `let x = 1;` 换成含中文和 Emoji 的语句。
    let from = text.to_string().find("let x").unwrap();
    let from = text.byte_to_char(from);
    let removed_chars = "let x = 1;".chars().count();
    host.changed(
        "file:///tmp/winc-lsp-test.txt",
        &[SyncChange {
            start: from,
            removed: "let x = 1;".to_owned(),
            inserted: "let s = \"中文😀\";".to_owned(),
        }],
    );
    let updated = text
        .to_string()
        .replacen("let x = 1;", "let s = \"中文😀\";", 1);
    let updated_rope = Rope::from_str(&updated);
    assert_eq!(
        updated_rope.len_chars(),
        end - removed_chars + "let s = \"中文😀\";".chars().count()
    );
    let seq = complete(&mut host, &updated_rope, updated_rope.len_chars());
    let Event::Completion { items, .. } = wait(
        &mut host,
        "同步后的补全",
        |event| matches!(event, Event::Completion { seq: got, .. } if *got == seq),
    ) else {
        unreachable!()
    };
    assert_eq!(items[0].label, format!("{updated} @3:0"));
    host.shutdown();
}

#[test]
fn stale_responses_are_dropped() {
    let Some(settings) = settings(&[("WINC_FAKE_DELAY", "120")], Duration::from_secs(3)) else {
        return;
    };
    let mut host = Host::new(settings);
    let text = Rope::from_str("ab\ncd\n");
    // 先启动（第一次请求要等 initialize，延迟不影响它）。
    complete(&mut host, &text, 0);
    wait(&mut host, "首次补全", |event| {
        matches!(event, Event::Completion { .. })
    });

    // 连续发两个请求：第一个的应答晚于第二个发出，客户端只采用**最后一个**。
    let first = complete(&mut host, &text, 2);
    let second = complete(&mut host, &text, 5);
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut events = Vec::new();
    let done = |events: &[Event]| {
        events
            .iter()
            .any(|event| matches!(event, Event::Completion { seq, .. } if *seq == second))
    };
    while !done(&events) {
        if let Some(event) = host.poll() {
            events.push(event);
        }
        assert!(Instant::now() < deadline, "等待第二个补全超时");
        std::thread::sleep(Duration::from_millis(10));
    }
    let seen: Vec<u64> = events
        .iter()
        .filter_map(|event| match event {
            Event::Completion { seq, .. } => Some(*seq),
            _ => None,
        })
        .collect();
    assert!(!seen.contains(&first), "过期应答应当被丢弃：{seen:?}");
    let items = events
        .iter()
        .find_map(|event| match event {
            Event::Completion { seq, items, .. } if *seq == second => Some(items),
            _ => None,
        })
        .expect("收到第二个补全项");
    assert_eq!(items[0].label, "ab\ncd\n @1:2");
    host.shutdown();
}

#[test]
fn hanging_server_times_out_without_blocking() {
    let Some(settings) = settings(&[("WINC_FAKE_HANG", "1")], Duration::from_millis(150)) else {
        return;
    };
    let mut host = Host::new(settings);
    let text = Rope::from_str("abc\n");
    let seq = complete(&mut host, &text, 1);
    let Event::TimedOut { seq: got, .. } = wait(&mut host, "超时事件", |event| {
        matches!(event, Event::TimedOut { .. })
    }) else {
        unreachable!()
    };
    assert_eq!(got, seq);
    host.shutdown();
}

#[test]
fn accepts_and_resolves_completion_items() {
    let Some(settings) = settings(&[], Duration::from_secs(2)) else {
        return;
    };
    let mut host = Host::new(settings);
    let text = Rope::from_str("x\n");
    complete(&mut host, &text, 1);
    wait(&mut host, "补全", |event| {
        matches!(event, Event::Completion { .. })
    });
    let seq = complete(&mut host, &text, 1);
    let Event::Completion { server, items, .. } = wait(
        &mut host,
        "补全",
        |event| matches!(event, Event::Completion { seq: got, .. } if *got == seq),
    ) else {
        unreachable!()
    };
    let raw = items[0].raw.clone().expect("支持 resolve 时应保留原始条目");
    host.resolve(server, seq, 0, raw);
    let Event::Resolved { item, .. } = wait(&mut host, "详情", |event| {
        matches!(event, Event::Resolved { .. })
    }) else {
        unreachable!()
    };
    assert_eq!(item.unwrap().detail.as_deref(), Some("resolved"));
    host.shutdown();
}
