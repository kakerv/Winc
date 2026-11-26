//! LSP 方法补全列表的界面测试：绘制、键盘选择、插入与收起。

use winit::keyboard::{Key, NamedKey};

use super::*;
use crate::app::editor::completion::{Candidate, Open};
use winc_lsp::CompletionItem;

/// 构造一条候选。
fn item(label: &str, detail: &str, text: &str) -> Candidate {
    Candidate {
        server: 0,
        index: 0,
        item: CompletionItem {
            label: label.to_owned(),
            detail: (!detail.is_empty()).then(|| detail.to_owned()),
            documentation: None,
            filter_text: None,
            sort_text: None,
            text: Some(text.to_owned()),
            edit: None,
            kind: None,
            label_details: None,
            raw: None,
        },
        resolved: false,
    }
}

/// 打开一个文档并在光标处放一份打开着的补全列表。
fn with_completion(name: &str) -> (App, PathBuf) {
    let dir = sample_folder(name);
    let mut app = app_with(&dir.join("short.rs"), false);
    paint(&mut app);
    let doc = app.editor.active().unwrap();
    let offset = doc.selection.head;
    app.completion.open = Some(Open {
        doc: doc.id,
        offset,
        range: (offset, offset),
        items: vec![
            item("println!", "macro println", "println!(\"\")"),
            item("print", "macro print", "print!(\"\")"),
        ],
        selected: 0,
        first: 0,
        seq: 1,
        dismissed: false,
    });
    (app, dir)
}

#[test]
fn the_list_is_drawn_below_the_caret_and_rows_are_clickable() {
    let (mut app, dir) = with_completion("completion-draw");
    paint(&mut app);
    let card = app.hits.completion_card.expect("列表应当画出");
    let editor = app.layout.editor;
    assert!(card.x >= editor.x && card.right() <= editor.right());
    assert!(card.y >= editor.y && card.bottom() <= editor.bottom());
    assert_eq!(app.hits.completion.len(), 2);
    let (row, index) = app.hits.completion[1];
    assert_eq!(index, 1);

    // 点击第二行：插入它的文字，列表收起。
    click(&mut app, (row.x + row.w / 2.0, row.y + row.h / 2.0));
    assert!(app.completion.open.is_none());
    let text = app
        .editor
        .active()
        .unwrap()
        .text()
        .rope()
        .unwrap()
        .to_string();
    assert!(text.starts_with("print!(\"\")"), "{text:?}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn arrows_move_the_selection_and_enter_inserts_it() {
    let (mut app, dir) = with_completion("completion-keys");
    let down = Key::Named(NamedKey::ArrowDown);
    assert!(app.completion_key(&down));
    assert_eq!(app.completion.open.as_ref().unwrap().selected, 1);
    let enter = Key::Named(NamedKey::Enter);
    assert!(app.completion_key(&enter));
    assert!(app.completion.open.is_none());
    let text = app
        .editor
        .active()
        .unwrap()
        .text()
        .rope()
        .unwrap()
        .to_string();
    assert!(text.starts_with("print!(\"\")"), "{text:?}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn escape_dismisses_until_the_text_changes() {
    let (mut app, dir) = with_completion("completion-escape");
    let escape = Key::Named(NamedKey::Escape);
    assert!(app.completion_key(&escape));
    assert!(app.completion.open.as_ref().unwrap().dismissed);
    paint(&mut app);
    assert!(app.hits.completion_card.is_none(), "收起后不再绘制");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn typing_filters_the_list_and_moves_the_range() {
    let (mut app, dir) = with_completion("completion-filter");
    let doc = app.editor.active_mut().unwrap();
    doc.selection = winc_core::Selection::point(0);
    app.run(winc_editor::Command::Insert("pr".to_owned()));
    let open = app.completion.open.as_ref().expect("输入后列表仍在");
    let labels: Vec<&str> = open
        .items
        .iter()
        .map(|candidate| candidate.item.label.as_str())
        .collect();
    assert_eq!(labels, ["println!", "print"]);
    assert_eq!(open.range, (0, 2));
    std::fs::remove_dir_all(dir).unwrap();
}
