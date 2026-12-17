//! Telegram 富消息渲染。
//!
//! 棋盘是 `inputPageBlockTable`，状态是引用块，棋谱是可展开引用，操作是
//! `inputPageBlockButtonRow` 里的原生回调按钮。字段形状对齐 TDLib 1.8.70。

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use serde_json::{Value, json};

use crate::game::{BLACK, Game, Outcome, SIZE, WHITE};

pub const ACTION_NEW: &str = "new";
pub const ACTION_UNDO: &str = "undo";
pub const ACTION_RESIGN: &str = "resign";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallbackAction {
    New,
    Undo,
    Resign,
    Place { row: usize, col: usize },
}

pub fn rich_content(game: &Game) -> Value {
    let mut blocks = vec![board_table(game), status_block(game)];
    if !game.moves.is_empty() {
        blocks.push(history_block(game));
    }

    if game.outcome == Outcome::Playing {
        blocks.push(button_row("🔄 新对局", ACTION_NEW, "buttonStylePrimary"));
        blocks.push(button_row("↩️ 悔棋", ACTION_UNDO, "buttonStyleDefault"));
        blocks.push(button_row("🏳️ 认输", ACTION_RESIGN, "buttonStyleDanger"));
    } else {
        blocks.push(button_row(
            "🔄 开始新对局",
            ACTION_NEW,
            "buttonStylePrimary",
        ));
    }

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

pub fn status_text(game: &Game) -> String {
    match game.outcome {
        Outcome::Playing if game.moves.is_empty() => "你先手（黑棋） — 点击棋盘空位落子".to_owned(),
        Outcome::Playing => "轮到你了（黑棋） — 点击棋盘空位落子".to_owned(),
        Outcome::BlackWon => "你赢了！五子连珠 🎉".to_owned(),
        Outcome::WhiteWon if game.resigned => "你已认输，AI 获胜。".to_owned(),
        Outcome::WhiteWon => "AI 获胜。再来一局？".to_owned(),
        Outcome::Draw => "棋盘已满，和棋。".to_owned(),
    }
}

pub fn decode_callback_action(data: &str) -> Option<CallbackAction> {
    let text = String::from_utf8(decode_callback_bytes(data)?).ok()?;
    let action = text.strip_prefix("gomoku:")?;
    match action {
        ACTION_NEW => Some(CallbackAction::New),
        ACTION_UNDO => Some(CallbackAction::Undo),
        ACTION_RESIGN => Some(CallbackAction::Resign),
        _ => parse_place(action),
    }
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

fn board_table(game: &Game) -> Value {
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
            cells.push(table_button_cell(symbol, row, col, (row + col) % 2 == 1));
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

fn table_button_cell(symbol: &str, row: usize, col: usize, is_header: bool) -> Value {
    let data = STANDARD.encode(format!("gomoku:place:{row}:{col}"));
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
                    "data": data,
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

fn status_block(game: &Game) -> Value {
    let (headline, hint) = match game.outcome {
        Outcome::Playing if game.moves.is_empty() => ("你先手（黑棋）", " — 点击棋盘空位落子"),
        Outcome::Playing => ("轮到你了（黑棋）", " — 点击棋盘空位落子"),
        Outcome::BlackWon => ("你赢了！五子连珠 🎉", ""),
        Outcome::WhiteWon if game.resigned => ("你已认输，AI 获胜。", ""),
        Outcome::WhiteWon => ("AI 获胜。", " 再来一局？"),
        Outcome::Draw => ("棋盘已满，和棋。", ""),
    };
    let text = if hint.is_empty() {
        json!({
            "@type": "richTextBold",
            "text": plain(headline),
        })
    } else {
        json!({
            "@type": "richTexts",
            "texts": [
                { "@type": "richTextBold", "text": plain(headline) },
                plain(hint),
            ],
        })
    };
    json!({
        "@type": "inputPageBlockBlockQuote",
        "blocks": [
            {
                "@type": "inputPageBlockParagraph",
                "text": text,
            }
        ],
        "credit": null,
    })
}

fn history_block(game: &Game) -> Value {
    let mut lines = Vec::new();
    for (index, pair) in game.moves.chunks(2).enumerate() {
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

fn button_row(label: &str, action: &str, style: &str) -> Value {
    let data = STANDARD.encode(format!("gomoku:{action}"));
    json!({
        "@type": "inputPageBlockButtonRow",
        "buttons": [
            {
                "@type": "inlineButton",
                "text": plain(label),
                "style": { "@type": style },
                "type": {
                    "@type": "inlineKeyboardButtonTypeCallback",
                    "data": data,
                },
            }
        ],
        "align": null,
    })
}

fn plain(text: &str) -> Value {
    json!({ "@type": "richTextPlain", "text": text })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rendered_content_uses_tdlb_rich_table_and_buttons() {
        let mut game = Game::new();
        game.place_human(4, 4).unwrap();
        let content = rich_content(&game);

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
        assert_eq!(rows[1][1]["is_header"], false);
        assert_eq!(rows[1][2]["is_header"], true);
        for row in rows.iter().skip(1) {
            for cell in row.as_array().unwrap().iter().skip(1) {
                assert_eq!(cell["text"]["@type"], "richTextButton");
            }
        }
        assert_eq!(rows[5][5]["text"]["@type"], "richTextButton");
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
        assert_eq!(blocks[5]["@type"], "inputPageBlockButtonRow");
    }

    #[test]
    fn callback_actions_round_trip_through_base64() {
        let content = rich_content(&Game::new());
        let blocks = content["message"]["source"]["blocks"].as_array().unwrap();
        let data = blocks[2]["buttons"][0]["type"]["data"].as_str().unwrap();
        assert_eq!(decode_callback_action(data), Some(CallbackAction::New));
        assert_eq!(decode_callback_action("bm90LWdvbW9rdQ=="), None);

        let board = blocks[0]["cells"].as_array().unwrap();
        let place = board[1][1]["text"]["button"]["type"]["data"]
            .as_str()
            .unwrap();
        assert_eq!(
            decode_callback_action(place),
            Some(CallbackAction::Place { row: 0, col: 0 })
        );
        let bottom_right = board[10][10]["text"]["button"]["type"]["data"]
            .as_str()
            .unwrap();
        assert_eq!(
            decode_callback_action(bottom_right),
            Some(CallbackAction::Place { row: 9, col: 9 })
        );
    }

    #[test]
    fn finished_game_only_offers_a_new_game() {
        let mut game = Game::new();
        game.resign();
        let content = rich_content(&game);
        let blocks = content["message"]["source"]["blocks"].as_array().unwrap();
        assert_eq!(
            blocks.last().unwrap()["buttons"].as_array().unwrap().len(),
            1
        );
        assert_eq!(
            blocks.last().unwrap()["buttons"][0]["type"]["@type"],
            "inlineKeyboardButtonTypeCallback"
        );
        assert!(status_text(&game).contains("认输"));
    }
}
