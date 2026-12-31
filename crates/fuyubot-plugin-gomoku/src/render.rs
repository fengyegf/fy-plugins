//! Telegram 富消息渲染。
//!
//! 棋盘是 `inputPageBlockTable`，状态是引用块，棋谱是可展开引用，操作是
//! `inputPageBlockButtonRow` 里的原生回调按钮。字段形状对齐 TDLib 1.8.70。
//!
//! 一枚棋盘的完整生命周期分两段：等待接受（只有“接受棋局”“取消”），
//! 接受后进入对弈（棋盘可点、轮流落子）。私聊人机与群聊双人共用这套
//! 渲染，只是文案和落子归属不同。

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use serde_json::{Value, json};

use crate::game::{BLACK, Game, Outcome, SIZE, WHITE};

pub const ACTION_NEW: &str = "new";
pub const ACTION_UNDO: &str = "undo";
pub const ACTION_RESIGN: &str = "resign";
pub const ACTION_JOIN: &str = "join";
pub const ACTION_CANCEL: &str = "cancel";

/// 展示用的对局上下文：谁在执黑、谁在执白、是否双人。
#[derive(Debug, Clone)]
pub struct View {
    pub game: Game,
    pub game_id: String,
    pub two_player: bool,
    pub black: Option<String>,
    pub white: Option<String>,
    /// 该棋盘是否还处于“等待接受”状态（群聊发起后、对方点接受前）。
    pub joined: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallbackAction {
    New,
    Undo,
    Resign,
    Join,
    Cancel,
    Place { row: usize, col: usize },
}

/// 从 Base64 回调数据里解出来的动作连同对局 ID。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallbackData {
    pub game_id: String,
    pub action: CallbackAction,
}

pub fn rich_content(view: &View) -> Value {
    let mut blocks = vec![board_table(view), header_block(view)];
    if !view.game.moves.is_empty() {
        blocks.push(history_block(view));
    }
    blocks.extend(action_rows(view));
    message_envelope(blocks)
}

/// 私聊人机的便捷入口：无需对局 ID 的旧语义仍走这条。
pub fn human_vs_ai(game: &Game) -> View {
    View {
        game: game.clone(),
        game_id: String::new(),
        two_player: false,
        black: None,
        white: None,
        joined: true,
    }
}

/// 状态区纯文本，供日志/测试断言。
pub fn status_text(view: &View) -> String {
    let game = &view.game;
    if !view.joined {
        return "等待接受棋局".to_owned();
    }
    match game.outcome {
        Outcome::Playing if view.two_player => {
            let turn = if game.side_to_move() == BLACK {
                "黑棋"
            } else {
                "白棋"
            };
            format!("轮到{turn}落子")
        }
        Outcome::Playing if game.moves.is_empty() => "你先手（黑棋） — 点击棋盘空位落子".to_owned(),
        Outcome::Playing => "轮到你了（黑棋） — 点击棋盘空位落子".to_owned(),
        Outcome::BlackWon if view.two_player => "黑棋五子连珠，获胜！".to_owned(),
        Outcome::WhiteWon if view.two_player => "白棋五子连珠，获胜！".to_owned(),
        Outcome::Draw => "棋盘已满，和棋。".to_owned(),
        Outcome::BlackWon => "你赢了！五子连珠 🎉".to_owned(),
        Outcome::WhiteWon if game.resigned => "你已认输，AI 获胜。".to_owned(),
        Outcome::WhiteWon => "AI 获胜。再来一局？".to_owned(),
    }
}

pub fn decode_callback_action(data: &str) -> Option<CallbackAction> {
    decode_callback_data(data).map(|parsed| parsed.action)
}

/// 解出 `gomoku:<gid>:<action>`（无 gid 的旧数据也兼容，返回空 gid）。
pub fn decode_callback_data(data: &str) -> Option<CallbackData> {
    let text = String::from_utf8(decode_callback_bytes(data)?).ok()?;
    let rest = text.strip_prefix("gomoku:")?;
    let (game_id, action) = match rest.split_once(':') {
        Some((id, action)) if !id.is_empty() => (id.to_owned(), action),
        _ => (String::new(), rest),
    };
    let action = match action {
        ACTION_NEW => CallbackAction::New,
        ACTION_UNDO => CallbackAction::Undo,
        ACTION_RESIGN => CallbackAction::Resign,
        ACTION_JOIN => CallbackAction::Join,
        ACTION_CANCEL => CallbackAction::Cancel,
        _ => parse_place(action)?,
    };
    Some(CallbackData { game_id, action })
}

pub fn callback_belongs_to_gomoku(data: &str) -> bool {
    decode_callback_bytes(data).is_some_and(|bytes| bytes.starts_with(b"gomoku:"))
}

fn decode_callback_bytes(data: &str) -> Option<Vec<u8>> {
    STANDARD
        .decode(data)
        .or_else(|_| STANDARD_NO_PAD.decode(data))
        .ok()
}

fn parse_place(action: &str) -> Option<CallbackAction> {
    let mut parts = action.strip_prefix("place:")?.split(':');
    let row = parts.next()?.parse::<usize>().ok()?;
    let col = parts.next()?.parse::<usize>().ok()?;
    if parts.next().is_some() || row >= SIZE || col >= SIZE {
        return None;
    }
    Some(CallbackAction::Place { row, col })
}

fn encode_action(game_id: &str, action: &str) -> String {
    let text = if game_id.is_empty() {
        format!("gomoku:{action}")
    } else {
        format!("gomoku:{game_id}:{action}")
    };
    STANDARD.encode(text)
}

fn message_envelope(blocks: Vec<Value>) -> Value {
    json!({
        "@type": "inputMessageRichMessage",
        "message": {
            "@type": "inputRichMessage",
            "source": {
                "@type": "richMessageSourceBlocks",
                "blocks": blocks,
            },
            "is_rtl": false,
            "detect_automatic_blocks": false,
        },
        "clear_draft": true,
    })
}

fn board_table(view: &View) -> Value {
    let game = &view.game;
    let playable = view.joined;
    let mut rows = Vec::with_capacity(SIZE + 1);
    let mut header = Vec::with_capacity(SIZE + 1);
    header.push(table_label_cell(" "));
    for col in 0..SIZE {
        header.push(table_label_cell(&((b'a' + col as u8) as char).to_string()));
    }
    rows.push(Value::Array(header));

    for (row, board_row) in game.board.iter().enumerate() {
        let mut cells = Vec::with_capacity(SIZE + 1);
        cells.push(table_label_cell(&(SIZE - row).to_string()));
        for (col, &stone) in board_row.iter().enumerate() {
            let symbol = match stone {
                BLACK => "\u{00A0}⚫\u{00A0}",
                WHITE => "\u{00A0}⚪\u{00A0}",
                _ => "\u{00A0}＋\u{00A0}",
            };
            let striped = (row + col) % 2 == 1;
            cells.push(if playable {
                table_button_cell(symbol, &view.game_id, row, col, striped)
            } else {
                table_plain_cell(symbol, striped)
            });
        }
        rows.push(Value::Array(cells));
    }

    json!({
        "@type": "inputPageBlockTable",
        "caption": plain(""),
        "cells": rows,
        "is_bordered": false,
        "is_striped": false,
        "is_compact": true,
    })
}

fn table_button_cell(
    symbol: &str,
    game_id: &str,
    row: usize,
    col: usize,
    is_header: bool,
) -> Value {
    json!({
        "@type": "pageBlockTableCell",
        "text": {
            "@type": "richTextButton",
            "button": {
                "@type": "inlineButton",
                "text": plain(symbol),
                "style": { "@type": "buttonStyleLink" },
                "type": {
                    "@type": "inlineKeyboardButtonTypeCallback",
                    "data": encode_action(game_id, &format!("place:{row}:{col}")),
                },
            },
        },
        "is_header": is_header,
        "colspan": 1,
        "rowspan": 1,
        "align": { "@type": "pageBlockHorizontalAlignmentCenter" },
        "valign": { "@type": "pageBlockVerticalAlignmentMiddle" },
    })
}

/// 等待接受阶段整盘不可点，格子退化成普通文字。
fn table_plain_cell(symbol: &str, is_header: bool) -> Value {
    json!({
        "@type": "pageBlockTableCell",
        "text": plain(symbol),
        "is_header": is_header,
        "colspan": 1,
        "rowspan": 1,
        "align": { "@type": "pageBlockHorizontalAlignmentCenter" },
        "valign": { "@type": "pageBlockVerticalAlignmentMiddle" },
    })
}

fn table_label_cell(text: &str) -> Value {
    json!({
        "@type": "pageBlockTableCell",
        "text": plain(text),
        "is_header": false,
        "colspan": 1,
        "rowspan": 1,
        "align": { "@type": "pageBlockHorizontalAlignmentCenter" },
        "valign": { "@type": "pageBlockVerticalAlignmentMiddle" },
    })
}

fn header_block(view: &View) -> Value {
    let mut paragraphs = Vec::new();
    if let Some(black) = &view.black {
        let line = match (&view.white, view.joined) {
            (Some(white), true) => format!("本场对局由 {black} 发起，对战 {white}"),
            _ => format!("本场对局由 {black} 发起，等待接受"),
        };
        paragraphs.push(paragraph(plain(&line)));
    }
    paragraphs.push(paragraph(bold(&status_text(view))));
    json!({
        "@type": "inputPageBlockBlockQuote",
        "blocks": paragraphs,
        "credit": null,
    })
}

fn paragraph(text: Value) -> Value {
    json!({ "@type": "inputPageBlockParagraph", "text": text })
}

fn bold(text: &str) -> Value {
    json!({ "@type": "richTextBold", "text": plain(text) })
}

fn history_block(view: &View) -> Value {
    let mut lines = Vec::new();
    for (index, pair) in view.game.moves.chunks(2).enumerate() {
        let mut line = format!("{}. 黑 {}", index + 1, pair[0].coordinate());
        if let Some(white) = pair.get(1) {
            line.push_str(&format!("  ·  白 {}", white.coordinate()));
        }
        lines.push(line);
    }
    json!({
        "@type": "inputPageBlockExpandableBlockQuote",
        "text": plain(&lines.join("\n")),
        "credit": null,
    })
}

fn action_rows(view: &View) -> Vec<Value> {
    if !view.joined {
        return vec![
            button_row(
                &[("✅ 接受棋局", "join", "buttonStylePrimary")],
                &view.game_id,
            ),
            button_row(
                &[("✖️ 取消", "cancel", "buttonStyleDefault")],
                &view.game_id,
            ),
        ];
    }
    if view.game.outcome == Outcome::Playing {
        return vec![
            button_row(&[("↩️ 悔棋", "undo", "buttonStyleDefault")], &view.game_id),
            button_row(&[("🏳️ 认输", "resign", "buttonStyleDanger")], &view.game_id),
        ];
    }
    vec![button_row(
        &[("🔄 开始新对局", "new", "buttonStylePrimary")],
        &view.game_id,
    )]
}

fn button_row(buttons: &[(&str, &str, &str)], game_id: &str) -> Value {
    let items: Vec<Value> = buttons
        .iter()
        .map(|(label, action, style)| {
            json!({
                "@type": "inlineButton",
                "text": plain(label),
                "style": { "@type": style },
                "type": {
                    "@type": "inlineKeyboardButtonTypeCallback",
                    "data": encode_action(game_id, action),
                },
            })
        })
        .collect();
    json!({
        "@type": "inputPageBlockButtonRow",
        "buttons": items,
        "align": null,
    })
}

fn plain(text: &str) -> Value {
    json!({ "@type": "richTextPlain", "text": text })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn duel(joined: bool) -> View {
        View {
            game: Game::new(),
            game_id: "g1".to_owned(),
            two_player: true,
            black: Some("Alice".to_owned()),
            white: Some("Bob".to_owned()),
            joined,
        }
    }

    #[test]
    fn rendered_content_uses_tdlb_rich_table_and_buttons() {
        let mut game = Game::new();
        game.place_human(4, 4).unwrap();
        let content = rich_content(&human_vs_ai(&game));

        assert_eq!(content["@type"], "inputMessageRichMessage");
        assert_eq!(
            content["message"]["source"]["@type"],
            "richMessageSourceBlocks"
        );
        let blocks = content["message"]["source"]["blocks"].as_array().unwrap();
        assert_eq!(blocks[0]["@type"], "inputPageBlockTable");
        let rows = blocks[0]["cells"].as_array().unwrap();
        assert_eq!(rows.len(), 11);
        assert!(rows.iter().all(|row| row.as_array().unwrap().len() == 11));
        assert_eq!(blocks[0]["is_striped"], false);
        assert_eq!(rows[0][0]["is_header"], false);
        assert_eq!(rows[0][10]["text"]["text"], "j");
        assert_eq!(rows[10][0]["text"]["text"], "1");
        for row in rows.iter().skip(1) {
            for cell in row.as_array().unwrap().iter().skip(1) {
                assert_eq!(cell["text"]["@type"], "richTextButton");
            }
        }
        assert!(
            rows[5][5]["text"]["button"]["text"]["text"]
                .as_str()
                .unwrap()
                .contains('⚫')
        );
        assert_eq!(
            rows[5][5]["text"]["button"]["style"]["@type"],
            "buttonStyleLink"
        );

        assert_eq!(blocks[1]["@type"], "inputPageBlockBlockQuote");
        assert_eq!(blocks[2]["@type"], "inputPageBlockExpandableBlockQuote");
        assert_eq!(blocks[3]["@type"], "inputPageBlockButtonRow");
        assert_eq!(blocks[4]["@type"], "inputPageBlockButtonRow");
        assert_eq!(blocks.len(), 5);
        let labels: Vec<&str> = blocks[3..]
            .iter()
            .map(|block| block["buttons"][0]["text"]["text"].as_str().unwrap())
            .collect();
        assert_eq!(labels, vec!["↩️ 悔棋", "🏳️ 认输"]);
    }

    #[test]
    fn callback_data_carries_game_id_through_base64() {
        let content = rich_content(&duel(true));
        let blocks = content["message"]["source"]["blocks"].as_array().unwrap();
        let board = blocks[0]["cells"].as_array().unwrap();
        let place = board[1][1]["text"]["button"]["type"]["data"]
            .as_str()
            .unwrap();
        assert_eq!(
            decode_callback_data(place),
            Some(CallbackData {
                game_id: "g1".to_owned(),
                action: CallbackAction::Place { row: 0, col: 0 },
            })
        );
        let undo = blocks
            .iter()
            .find(|block| {
                block["buttons"][0]["type"]["data"]
                    .as_str()
                    .is_some_and(|data| decode_callback_action(data) == Some(CallbackAction::Undo))
            })
            .unwrap();
        let data = undo["buttons"][0]["type"]["data"].as_str().unwrap();
        assert_eq!(
            decode_callback_data(data),
            Some(CallbackData {
                game_id: "g1".to_owned(),
                action: CallbackAction::Undo,
            })
        );
        assert_eq!(decode_callback_action("b3RoZXI6bmV3"), None);
    }

    #[test]
    fn waiting_board_has_no_clickable_cells_and_offers_accept() {
        let content = rich_content(&duel(false));
        let blocks = content["message"]["source"]["blocks"].as_array().unwrap();
        let rows = blocks[0]["cells"].as_array().unwrap();
        for row in rows.iter().skip(1) {
            for cell in row.as_array().unwrap().iter().skip(1) {
                assert_eq!(cell["text"]["@type"], "richTextPlain");
            }
        }
        let labels: Vec<&str> = blocks
            .iter()
            .filter(|block| block["@type"] == "inputPageBlockButtonRow")
            .map(|block| block["buttons"][0]["text"]["text"].as_str().unwrap())
            .collect();
        assert_eq!(labels, vec!["✅ 接受棋局", "✖️ 取消"]);
        assert_eq!(status_text(&duel(false)), "等待接受棋局");
    }

    #[test]
    fn joined_duel_renders_both_names_and_turn_semantics() {
        let mut view = duel(true);
        view.game.place(4, 4).unwrap();
        let content = rich_content(&view);
        let blocks = content["message"]["source"]["blocks"].as_array().unwrap();
        let quote = &blocks[1]["blocks"];
        assert_eq!(quote[0]["text"]["text"], "本场对局由 Alice 发起，对战 Bob");
        assert_eq!(quote[1]["text"]["@type"], "richTextBold");
        assert_eq!(status_text(&view), "轮到白棋落子");
        view.game.place(3, 3).unwrap();
        assert_eq!(status_text(&view), "轮到黑棋落子");
    }

    #[test]
    fn finished_game_only_offers_a_new_game() {
        let mut game = Game::new();
        game.resign();
        let content = rich_content(&human_vs_ai(&game));
        let blocks = content["message"]["source"]["blocks"].as_array().unwrap();
        assert_eq!(
            blocks.last().unwrap()["buttons"].as_array().unwrap().len(),
            1
        );
        assert_eq!(
            blocks.last().unwrap()["buttons"][0]["type"]["@type"],
            "inlineKeyboardButtonTypeCallback"
        );
        assert!(status_text(&human_vs_ai(&game)).contains("认输"));
    }
}
