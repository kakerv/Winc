//! LSP 方法补全列表：光标下方（放不下时上方）的卡片，每行是候选的名字和右侧的简短说明
//! （函数签名等），选中的行铺底色。列表大小固定，键盘换选中项时随之滚动。

use super::*;
use crate::app::editor::completion::VISIBLE_ROWS;
use crate::view::popup_menu::{MARGIN, band_ink};

/// 列表的最小、最大宽度（逻辑像素）。
const WIDTH: (f32, f32) = (220.0, 480.0);
/// 每行的高度（逻辑像素）。
const ROW: f32 = 22.0;
/// 卡片内上下的留白（逻辑像素）。
const PAD: f32 = 6.0;
/// 行内左右两侧的留白（逻辑像素）。
const INSET: f32 = 8.0;
/// 名字之后到说明文字的间距（逻辑像素）。
const DETAIL_GAP: f32 = 12.0;
/// 选中行的底色与行之间的间隙（逻辑像素）。
const BAND_INSET: f32 = 1.0;
/// 说明文字至少留出的宽度（逻辑像素），太窄时不显示。
const DETAIL_MIN: f32 = 40.0;

/// 绘制补全列表；列表没打开、已按 Esc 收起，或挂的文档不是当前文档时什么也不画，
/// 并清掉上一帧的命中范围。
pub(in crate::view) fn draw_completion(app: &mut App, frame: &mut Frame<'_>) {
    app.hits.completion_card = None;
    app.hits.completion.clear();
    let current = app.editor.active().map(|doc| doc.id);
    let Some(open) = &app.completion.open else {
        return;
    };
    if open.dismissed
        || open.items.is_empty()
        || Some(open.doc) != current
        || app.overlay_area() != app.layout.editor
    {
        return;
    }
    let Some(caret) = app.ime.cursor else {
        return;
    };
    let (size, small) = (app.fonts.ui, app.fonts.ui_small);
    let n = open.items.len();
    let shown = n.min(VISIBLE_ROWS);
    let selected = open.selected.min(n - 1);
    let first = open.first.min(n.saturating_sub(shown));

    // 宽度：最宽的名字 + 说明，限制在最小、最大之间。
    let rows: Vec<(String, String)> = open
        .items
        .iter()
        .map(|candidate| {
            let mut detail = candidate.item.detail.clone().unwrap_or_default();
            if detail.is_empty()
                && let Some(extra) = &candidate.item.label_details
            {
                detail = extra.clone();
            }
            (candidate.item.label.clone(), detail)
        })
        .collect();
    let widest = rows
        .iter()
        .skip(first)
        .take(shown)
        .map(|(label, detail)| {
            let detail = if detail.is_empty() {
                0.0
            } else {
                DETAIL_GAP + frame.measure(FontKind::Ui, small, detail)
            };
            frame.measure(FontKind::Ui, size, label) + detail
        })
        .fold(0.0, f32::max);
    let area = app.layout.editor;
    let w = (2.0 * INSET + widest)
        .clamp(WIDTH.0, WIDTH.1)
        .min(area.w - 2.0 * MARGIN);
    let h = 2.0 * PAD + shown as f32 * ROW;
    let x = caret.x.min(area.right() - MARGIN - w).max(area.x + MARGIN);
    let below = caret.bottom() + 4.0;
    let y = if below + h <= area.bottom() - MARGIN {
        below
    } else {
        (caret.y - 4.0 - h).max(area.y + MARGIN)
    };
    let card = Rect::new(x.round(), y.round(), w.round(), h);
    let p = app.palette;
    draw_card(frame, p, card, RADIUS_POPUP, p.popup_bg);
    let clip = card.inset(0.0, PAD);
    let mut hits = Vec::with_capacity(shown);
    for i in first..first + shown {
        let Some((label, detail)) = rows.get(i) else {
            break;
        };
        let top = card.y + PAD + (i - first) as f32 * ROW;
        let row = Rect::new(card.x, top, card.w, ROW);
        let band = row.inset(INSET - 2.0, BAND_INSET);
        let (ink, dim) = if i == selected {
            frame.rect_clipped(band, p.accent_fill, RADIUS_ROW, clip);
            band_ink(p)
        } else {
            (p.text, p.text_dim)
        };
        let left = row.x + INSET;
        let right = row.right() - INSET;
        // 说明靠右，名字占剩下的宽度。
        let detail_w = if detail.is_empty() {
            0.0
        } else {
            frame.measure(FontKind::Ui, small, detail)
        };
        let show_detail = !detail.is_empty() && right - left - detail_w - DETAIL_GAP > DETAIL_MIN;
        let name_room = if show_detail {
            right - left - detail_w - DETAIL_GAP
        } else {
            right - left
        };
        let shown_label = ellipsize(frame, label, size, name_room.max(0.0));
        ui_text(frame, app, left, row, &shown_label, ink, clip);
        if show_detail {
            ui_text_small(frame, app, right - detail_w, row, detail, dim, clip);
        }
        hits.push((row, i));
    }
    app.hits.completion = hits;
    app.hits.completion_card = Some(card);
}
