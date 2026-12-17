//! 收件箱与状态机：只处理私聊里的 `/gomoku` 命令和棋盘回调。

use std::collections::HashMap;
use std::ffi::{c_char, c_void};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::Duration;

use fuyubot_plugin_api::{HostApi, HostExt, LogLevel, parse_payload};
use serde_json::Value;

use crate::game::{Game, Outcome};
use crate::render::{self, CallbackAction};
use crate::transport;

const SEND_TIMEOUT_MS: u64 = 30_000;
const IDLE_TICK: Duration = Duration::from_millis(200);

const HELP: &str = "五子棋（仅私聊）\n\n\
• /gomoku 或 /gomoku new — 开始新对局（你执黑先手，AI 执白）\n\
• 直接点击棋盘上的空位 — 落子\n\
• /gomoku undo — 悔棋\n\
• /gomoku resign — 认输\n\
• 棋盘下方的按钮也支持新对局、悔棋、认输";

pub struct Worker {
    sender: Box<mpsc::Sender<Value>>,
    shutdown: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    pub fn start(host: HostApi) -> Result<Self, String> {
        let (sender, receiver) = mpsc::channel::<Value>();
        let shutdown = Arc::new(AtomicBool::new(false));
        let thread_shutdown = Arc::clone(&shutdown);
        let thread = std::thread::Builder::new()
            .name("gomoku-worker".to_owned())
            .spawn(move || run_loop(host, receiver, thread_shutdown))
            .map_err(|error| format!("启动 gomoku worker 失败：{error}"))?;
        Ok(Self {
            sender: Box::new(sender),
            shutdown,
            thread: Some(thread),
        })
    }

    pub fn sender_ptr(&self) -> *mut c_void {
        (&*self.sender as *const mpsc::Sender<Value>) as *mut c_void
    }

    fn shutdown(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub extern "C-unwind" fn on_update(user: *mut c_void, payload: *const c_char) -> i32 {
    if user.is_null() || payload.is_null() {
        return -1;
    }
    // SAFETY: 宿主保证 payload 是本次回调期间有效的 NUL 结尾 JSON 字符串。
    let update = unsafe { parse_payload(payload) };
    // SAFETY: user 来自 Worker::sender_ptr()，Sender 由 Worker 持有。
    let sender = unsafe { &*(user as *const mpsc::Sender<Value>) };
    if sender.send(update).is_err() {
        return -1;
    }
    0
}

fn run_loop(host: HostApi, receiver: Receiver<Value>, shutdown: Arc<AtomicBool>) {
    let mut sessions = HashMap::<i64, Session>::new();
    while !shutdown.load(Ordering::SeqCst) {
        match receiver.recv_timeout(IDLE_TICK) {
            Ok(update) => handle_update(&host, &mut sessions, update),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
}

struct Session {
    game: Game,
    owner_user_id: i64,
    message_id: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct IncomingMessage {
    chat_id: i64,
    id: i64,
    sender_user_id: i64,
    text: String,
}

impl IncomingMessage {
    fn parse(update: &Value) -> Option<Self> {
        if update.get("@type").and_then(Value::as_str) != Some("updateNewMessage") {
            return None;
        }
        let message = update.get("message")?;
        let chat_id = message.get("chat_id").and_then(Value::as_i64)?;
        if chat_id <= 0 || message.get("is_outgoing").and_then(Value::as_bool) == Some(true) {
            return None;
        }
        let content = message.get("content")?;
        if content.get("@type").and_then(Value::as_str) != Some("messageText") {
            return None;
        }
        let text = content.get("text")?.get("text")?.as_str()?.to_owned();
        let sender_user_id = message
            .get("sender_id")
            .filter(|sender| {
                sender.get("@type").and_then(Value::as_str) == Some("messageSenderUser")
            })
            .and_then(|sender| sender.get("user_id"))
            .and_then(Value::as_i64)
            .unwrap_or(chat_id);
        Some(Self {
            chat_id,
            id: message.get("id").and_then(Value::as_i64)?,
            sender_user_id,
            text,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CallbackQuery {
    id: i64,
    sender_user_id: i64,
    chat_id: i64,
    message_id: i64,
    action: CallbackAction,
}

impl CallbackQuery {
    fn parse(update: &Value) -> Option<Self> {
        if update.get("@type").and_then(Value::as_str) != Some("updateNewCallbackQuery") {
            return None;
        }
        let payload = update.get("payload")?;
        if payload.get("@type").and_then(Value::as_str) != Some("callbackQueryPayloadData") {
            return None;
        }
        let data = payload.get("data").and_then(Value::as_str)?;
        let action = render::decode_callback_action(data)?;
        Some(Self {
            id: json_i64(update.get("id")?)?,
            sender_user_id: json_i64(update.get("sender_user_id")?)?,
            chat_id: json_i64(update.get("chat_id")?)?,
            message_id: json_i64(update.get("message_id")?)?,
            action,
        })
    }
}

/// TDLib 的 JSON 里 int53 是数字，int64 是字符串（例如 callback query 的 `id`）。
fn json_i64(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_str()?.parse::<i64>().ok())
}

#[derive(Debug, PartialEq, Eq)]
struct CommandInput {
    name: String,
    args: String,
}

fn parse_text_input(text: &str) -> Option<CommandInput> {
    let trimmed = text.trim();
    let rest = trimmed.strip_prefix('/')?;
    let mut parts = rest.splitn(2, char::is_whitespace);
    let raw_name = parts.next()?.trim();
    if raw_name.is_empty() {
        return None;
    }
    let name = raw_name
        .split_once('@')
        .map(|(name, _)| name)
        .unwrap_or(raw_name)
        .to_ascii_lowercase();
    Some(CommandInput {
        name,
        args: parts.next().unwrap_or("").trim().to_owned(),
    })
}

fn handle_update(host: &HostApi, sessions: &mut HashMap<i64, Session>, update: Value) {
    if update.get("@type").and_then(Value::as_str) == Some("updateNewCallbackQuery") {
        if let Some(callback) = CallbackQuery::parse(&update) {
            handle_callback(host, sessions, callback);
        } else if let Some(data) = update
            .get("payload")
            .and_then(|payload| payload.get("data"))
            .and_then(Value::as_str)
            && render::callback_belongs_to_gomoku(data)
        {
            host.warn(&format!("gomoku: 无法解析棋盘回调数据：{data}"));
        }
        return;
    }
    let Some(message) = IncomingMessage::parse(&update) else {
        return;
    };
    if let Some(command) = parse_text_input(&message.text)
        && command.name == "gomoku"
    {
        handle_command(host, sessions, &message, &command.args);
    }
}

fn handle_command(
    host: &HostApi,
    sessions: &mut HashMap<i64, Session>,
    message: &IncomingMessage,
    args: &str,
) {
    let arg = args.trim().to_ascii_lowercase();
    match arg.as_str() {
        "" | "new" | "start" => begin_new_game(host, sessions, message),
        "help" | "?" => reply_logged(host, message, HELP),
        "undo" => command_undo(host, sessions, message),
        "resign" => command_resign(host, sessions, message),
        _ => reply_logged(
            host,
            message,
            "请直接点击棋盘上的空位落子；发送 /gomoku help 查看完整用法。",
        ),
    }
}

fn begin_new_game(host: &HostApi, sessions: &mut HashMap<i64, Session>, message: &IncomingMessage) {
    let game = Game::new();
    let content = render::rich_content(&game);
    match transport::reply_content(host, message.chat_id, message.id, &content, SEND_TIMEOUT_MS) {
        Ok(sent) => {
            sessions.insert(
                message.chat_id,
                Session {
                    game,
                    owner_user_id: message.sender_user_id,
                    message_id: sent.get("id").and_then(Value::as_i64).unwrap_or(0),
                },
            );
        }
        Err(error) => {
            host.warn(&format!("gomoku: 发送棋盘失败：{error}"));
            reply_logged(host, message, &format!("五子棋棋盘发送失败：{error}"));
        }
    }
}

fn command_undo(host: &HostApi, sessions: &mut HashMap<i64, Session>, message: &IncomingMessage) {
    let Some(session) = sessions.get_mut(&message.chat_id) else {
        reply_logged(
            host,
            message,
            "当前没有进行中的棋局，发送 /gomoku 开始一局。",
        );
        return;
    };
    if session.owner_user_id != message.sender_user_id {
        return;
    }
    if session.game.undo().is_none() {
        reply_logged(host, message, "还没有可以撤回的落子。");
        return;
    }
    let message_id = session.message_id;
    let content = render::rich_content(&session.game);
    edit_or_report(host, message, message_id, &content);
}

fn command_resign(host: &HostApi, sessions: &mut HashMap<i64, Session>, message: &IncomingMessage) {
    let Some(session) = sessions.get_mut(&message.chat_id) else {
        reply_logged(
            host,
            message,
            "当前没有进行中的棋局，发送 /gomoku 开始一局。",
        );
        return;
    };
    if session.owner_user_id != message.sender_user_id {
        return;
    }
    if !session.game.resign() {
        reply_logged(host, message, "对局已经结束，发送 /gomoku new 开始新一局。");
        return;
    }
    let message_id = session.message_id;
    let content = render::rich_content(&session.game);
    edit_or_report(host, message, message_id, &content);
}

fn handle_callback(host: &HostApi, sessions: &mut HashMap<i64, Session>, callback: CallbackQuery) {
    host.log(
        LogLevel::Debug,
        &format!(
            "gomoku: 收到回调 {:?} chat={} message={} sender={}",
            callback.action, callback.chat_id, callback.message_id, callback.sender_user_id
        ),
    );
    if callback.chat_id <= 0 {
        host.log(LogLevel::Debug, "gomoku: 拒绝群聊/非私聊回调");
        let _ = transport::answer_callback(host, callback.id, "五子棋仅支持在私聊中使用。", true);
        return;
    }
    let Some(session) = sessions.get_mut(&callback.chat_id) else {
        host.log(LogLevel::Debug, "gomoku: 回调对应的私聊没有活跃棋局");
        let _ = transport::answer_callback(
            host,
            callback.id,
            "这局棋已失效，发送 /gomoku 开始新局。",
            false,
        );
        return;
    };
    if session.owner_user_id != callback.sender_user_id {
        host.log(
            LogLevel::Debug,
            &format!(
                "gomoku: 回调用户不匹配 session_owner={} sender={}",
                session.owner_user_id, callback.sender_user_id
            ),
        );
        let _ = transport::answer_callback(host, callback.id, "只能操作自己的棋局。", false);
        return;
    }
    if session.message_id != callback.message_id {
        host.log(
            LogLevel::Debug,
            &format!(
                "gomoku: 回调消息不匹配 session_message={} callback_message={}",
                session.message_id, callback.message_id
            ),
        );
        let _ = transport::answer_callback(
            host,
            callback.id,
            "这是一条旧棋局消息，请使用最新棋盘。",
            false,
        );
        return;
    }

    let (toast, content) = match callback.action {
        CallbackAction::Place { row, col } => {
            if session.game.outcome != Outcome::Playing {
                let _ = transport::answer_callback(
                    host,
                    callback.id,
                    "对局已经结束，点击“开始新对局”继续。",
                    false,
                );
                return;
            }
            match session.game.place_human(row, col) {
                Ok(outcome) => {
                    let toast = match outcome {
                        Outcome::BlackWon => "五子连珠，你赢了！",
                        Outcome::WhiteWon => "AI 五子连珠，你输了。",
                        Outcome::Draw => "棋盘已满，和棋。",
                        Outcome::Playing => "",
                    };
                    (toast, render::rich_content(&session.game))
                }
                Err(error) => {
                    let _ = transport::answer_callback(host, callback.id, &error, false);
                    return;
                }
            }
        }
        CallbackAction::New => {
            session.game = Game::new();
            (
                "新对局开始，你执黑先手。",
                render::rich_content(&session.game),
            )
        }
        CallbackAction::Undo => {
            if session.game.undo().is_none() {
                let _ =
                    transport::answer_callback(host, callback.id, "还没有可以撤回的落子。", false);
                return;
            }
            ("已撤回上一回合。", render::rich_content(&session.game))
        }
        CallbackAction::Resign => {
            if !session.game.resign() {
                let _ = transport::answer_callback(host, callback.id, "对局已经结束。", false);
                return;
            }
            ("你已认输，AI 获胜。", render::rich_content(&session.game))
        }
    };
    let message_id = session.message_id;
    let _ = transport::answer_callback(host, callback.id, toast, false);
    if message_id <= 0 {
        return;
    }
    if let Err(error) = transport::edit_content(
        host,
        callback.chat_id,
        message_id,
        &content,
        SEND_TIMEOUT_MS,
    ) {
        host.warn(&format!("gomoku: 编辑棋盘失败：{error}"));
    }
}

fn edit_or_report(host: &HostApi, message: &IncomingMessage, message_id: i64, content: &Value) {
    // 离线回放的合成消息没有真实 message_id，跳过 edit，避免等满宿主超时。
    if message_id <= 0 {
        return;
    }
    match transport::edit_content(host, message.chat_id, message_id, content, SEND_TIMEOUT_MS) {
        Ok(_) => {}
        Err(error) => {
            host.warn(&format!("gomoku: 编辑棋盘失败：{error}"));
            reply_logged(host, message, &format!("棋盘更新失败：{error}"));
        }
    }
}

fn reply_logged(host: &HostApi, message: &IncomingMessage, text: &str) {
    if let Err(error) =
        transport::reply_plain(host, message.chat_id, message.id, text, SEND_TIMEOUT_MS)
    {
        host.warn(&format!("gomoku: 回复失败：{error}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use serde_json::json;

    fn message_update(chat_id: i64, text: &str, outgoing: bool) -> Value {
        json!({
            "@type": "updateNewMessage",
            "message": {
                "@type": "message",
                "id": 10,
                "chat_id": chat_id,
                "is_outgoing": outgoing,
                "sender_id": { "@type": "messageSenderUser", "user_id": 42 },
                "content": {
                    "@type": "messageText",
                    "text": { "@type": "formattedText", "text": text, "entities": [] }
                }
            }
        })
    }

    #[test]
    fn group_and_outgoing_messages_are_ignored() {
        assert!(IncomingMessage::parse(&message_update(-100, "/gomoku", false)).is_none());
        assert!(IncomingMessage::parse(&message_update(42, "/gomoku", true)).is_none());
        assert!(IncomingMessage::parse(&message_update(42, "/gomoku", false)).is_some());
    }

    #[test]
    fn commands_are_parsed_but_plain_coordinates_are_ignored() {
        assert_eq!(
            parse_text_input("/gomoku@mybot new"),
            Some(CommandInput {
                name: "gomoku".to_owned(),
                args: "new".to_owned(),
            })
        );
        assert_eq!(parse_text_input(" H8 "), None);
    }

    #[test]
    fn callback_parses_only_our_base64_actions() {
        let data = base64::engine::general_purpose::STANDARD.encode("gomoku:new");
        let update = json!({
            "@type": "updateNewCallbackQuery",
            "id": "99",
            "sender_user_id": 42,
            "chat_id": 42,
            "message_id": 10,
            "payload": {
                "@type": "callbackQueryPayloadData",
                "data": data,
            }
        });
        assert_eq!(
            CallbackQuery::parse(&update),
            Some(CallbackQuery {
                id: 99,
                sender_user_id: 42,
                chat_id: 42,
                message_id: 10,
                action: CallbackAction::New,
            })
        );

        let place = base64::engine::general_purpose::STANDARD.encode("gomoku:place:7:7");
        let move_update = json!({
            "@type": "updateNewCallbackQuery",
            "id": "100",
            "sender_user_id": 42,
            "chat_id": 42,
            "message_id": 10,
            "payload": {
                "@type": "callbackQueryPayloadData",
                "data": place,
            }
        });
        assert_eq!(
            CallbackQuery::parse(&move_update).map(|query| query.action),
            Some(CallbackAction::Place { row: 7, col: 7 })
        );

        let other = json!({
            "@type": "updateNewCallbackQuery",
            "id": 99,
            "sender_user_id": 42,
            "chat_id": 42,
            "message_id": 10,
            "payload": {
                "@type": "callbackQueryPayloadData",
                "data": "b3RoZXI6bmV3",
            }
        });
        assert!(CallbackQuery::parse(&other).is_none());
    }
}
