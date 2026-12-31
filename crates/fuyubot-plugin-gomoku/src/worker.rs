//! 收件箱与状态机。
//!
//! 私聊：`/gomoku` 开局，玩家执黑、AI 执白，保持原有节奏。
//! 群聊：`/gomoku` 发一条棋盘消息（记录发起人），任何人点“接受棋局”成为白棋，
//! 之后双方轮流点格子落子。一个会话同时只存在一局，对局结束后双方都可以点
//! “开始新对局”。棋盘以独立新消息发出并尽量删除触发它的命令消息；等待接受
//! 超过 60 秒、或对局结束后 30 秒内无人操作，自动清理棋盘消息。

use std::collections::HashMap;
use std::ffi::{c_char, c_void};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use fuyubot_plugin_api::{HostApi, HostExt, LogLevel, parse_payload};
use serde_json::Value;

use crate::game::{BLACK, Game, Outcome, WHITE};
use crate::render::{self, CallbackAction, View};
use crate::transport;

const SEND_TIMEOUT_MS: u64 = 30_000;
const IDLE_TICK: Duration = Duration::from_millis(200);
/// 群聊对局结束后多久无人操作就清理棋盘消息。
pub const FINISHED_TTL: Duration = Duration::from_secs(30);
/// 群聊棋盘创建后多久无人接受就销毁棋局。
pub const WAITING_TTL: Duration = Duration::from_secs(60);

const HELP_PRIVATE: &str = "五子棋（私聊）\n\n\
• /gomoku 或 /gomoku new — 开始新对局（你执黑先手，AI 执白）\n\
• 直接点击棋盘上的空位 — 落子\n\
• /gomoku undo — 悔棋\n\
• /gomoku resign — 认输\n\
• 棋盘下方的按钮也支持新对局、悔棋、认输";

const HELP_GROUP: &str = "五子棋（群聊）\n\n\
• /gomoku — 发起一局，棋盘下方点“接受棋局”成为白棋\n\
• 双方轮流直接点击棋盘上的空位落子\n\
• 棋盘下方的按钮支持悔棋、认输、开始新对局\n\
• 60 秒内无人接受，或对局结束后 30 秒无人操作，会自动清理棋盘";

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
    let mut next_game_id: u64 = 1;
    while !shutdown.load(Ordering::SeqCst) {
        match receiver.recv_timeout(IDLE_TICK) {
            Ok(update) => handle_update(&host, &mut sessions, &mut next_game_id, update),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        reap_expired(&host, &mut sessions, Instant::now());
    }
}

/// 清理到期的群聊对局：等待接受超时，或对局结束后无人操作超时。
/// 两种情况都删除棋盘消息并释放会话。
fn reap_expired(host: &HostApi, sessions: &mut HashMap<i64, Session>, now: Instant) {
    let expired: Vec<i64> = sessions
        .iter()
        .filter(|(_, session)| session.cleanup_at.is_some_and(|deadline| now >= deadline))
        .map(|(chat_id, _)| *chat_id)
        .collect();
    for chat_id in expired {
        if let Some(session) = sessions.remove(&chat_id) {
            cleanup_board(host, &session);
        }
    }
}

fn cleanup_board(host: &HostApi, session: &Session) {
    if session.message_id <= 0 {
        return;
    }
    if let Err(error) = transport::delete_messages(
        host,
        session.chat_id,
        &[session.message_id],
        SEND_TIMEOUT_MS,
    ) {
        host.warn(&format!(
            "gomoku: 清理棋盘消息失败 chat={} message={}：{error}",
            session.chat_id, session.message_id
        ));
    }
}

struct Session {
    chat_id: i64,
    game: Game,
    /// 发起人（黑棋）。
    owner_user_id: i64,
    /// 接受棋局的对手（白棋）；None 表示还在等待接受。
    joiner_user_id: Option<i64>,
    message_id: i64,
    game_id: String,
    /// 仅群聊：到点自动清理的截止时间。等待接受阶段是 60 秒，
    /// 对局结束后是 30 秒；对弈进行中为 None。接受棋局会清掉等待计时。
    cleanup_at: Option<Instant>,
}

impl Session {
    fn is_group(&self) -> bool {
        self.chat_id < 0
    }

    fn two_player(&self) -> bool {
        self.is_group()
    }

    fn joined(&self) -> bool {
        // 私聊没有“等待接受”阶段，开局即可落子。
        !self.two_player() || self.joiner_user_id.is_some()
    }

    /// 当前回合该谁落子。私聊里由 AI 应手，这里只用于双人。
    fn turn_user_id(&self) -> Option<i64> {
        if !self.two_player() || !self.joined() {
            return None;
        }
        let joiner = self.joiner_user_id?;
        Some(if self.game.side_to_move() == BLACK {
            self.owner_user_id
        } else {
            joiner
        })
    }

    fn is_participant(&self, user_id: i64) -> bool {
        user_id == self.owner_user_id || Some(user_id) == self.joiner_user_id
    }

    /// 该用户在这局的棋子颜色。私聊固定黑棋。
    fn side_of(&self, user_id: i64) -> Option<u8> {
        if user_id == self.owner_user_id {
            return Some(BLACK);
        }
        if Some(user_id) == self.joiner_user_id {
            return Some(WHITE);
        }
        None
    }

    fn view(&self, host: &HostApi) -> View {
        let mut black = None;
        let mut white = None;
        if self.two_player() {
            black = Some(
                transport::user_display_name(host, self.owner_user_id)
                    .unwrap_or_else(|| transport::fallback_display_name(self.owner_user_id)),
            );
            if let Some(joiner) = self.joiner_user_id {
                white = Some(
                    transport::user_display_name(host, joiner)
                        .unwrap_or_else(|| transport::fallback_display_name(joiner)),
                );
            }
        }
        View {
            game: self.game.clone(),
            game_id: self.game_id.clone(),
            two_player: self.two_player(),
            black,
            white,
            joined: self.joined(),
        }
    }

    fn set_outcome(&mut self, outcome: Outcome, now: Instant) {
        self.game.outcome = outcome;
        self.cleanup_at =
            (self.is_group() && outcome != Outcome::Playing).then(|| now + FINISHED_TTL);
    }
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
        if chat_id == 0 || message.get("is_outgoing").and_then(Value::as_bool) == Some(true) {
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

#[derive(Debug, Clone, PartialEq, Eq)]
struct CallbackQuery {
    id: i64,
    sender_user_id: i64,
    chat_id: i64,
    message_id: i64,
    game_id: String,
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
        let parsed = render::decode_callback_data(data)?;
        Some(Self {
            id: json_i64(update.get("id")?)?,
            sender_user_id: json_i64(update.get("sender_user_id")?)?,
            chat_id: json_i64(update.get("chat_id")?)?,
            message_id: json_i64(update.get("message_id")?)?,
            game_id: parsed.game_id,
            action: parsed.action,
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

fn handle_update(
    host: &HostApi,
    sessions: &mut HashMap<i64, Session>,
    next_game_id: &mut u64,
    update: Value,
) {
    if update.get("@type").and_then(Value::as_str) == Some("updateNewCallbackQuery") {
        if let Some(callback) = CallbackQuery::parse(&update) {
            handle_callback(host, sessions, next_game_id, callback);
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
        handle_command(host, sessions, next_game_id, &message, &command.args);
    }
}

fn handle_command(
    host: &HostApi,
    sessions: &mut HashMap<i64, Session>,
    next_game_id: &mut u64,
    message: &IncomingMessage,
    args: &str,
) {
    let arg = args.trim().to_ascii_lowercase();
    let is_group = message.chat_id < 0;
    match arg.as_str() {
        "" | "new" | "start" => {
            if is_group {
                begin_group_game(host, sessions, next_game_id, message);
            } else {
                begin_new_game(host, sessions, next_game_id, message);
            }
        }
        "help" | "?" => reply_logged(
            host,
            message,
            if is_group { HELP_GROUP } else { HELP_PRIVATE },
        ),
        "undo" => command_undo(host, sessions, message),
        "resign" => command_resign(host, sessions, message),
        _ => reply_logged(
            host,
            message,
            "请直接点击棋盘上的空位落子；发送 /gomoku help 查看完整用法。",
        ),
    }
}

fn next_id(next_game_id: &mut u64) -> String {
    let id = *next_game_id;
    *next_game_id = next_game_id.wrapping_add(1).max(1);
    format!("g{id}")
}

/// 私聊：开局即下，玩家执黑、AI 执白。
fn begin_new_game(
    host: &HostApi,
    sessions: &mut HashMap<i64, Session>,
    next_game_id: &mut u64,
    message: &IncomingMessage,
) {
    let game = Game::new();
    let game_id = next_id(next_game_id);
    let content = render::rich_content(&View {
        game: game.clone(),
        game_id: game_id.clone(),
        two_player: false,
        black: None,
        white: None,
        joined: true,
    });
    match transport::reply_content(host, message.chat_id, message.id, &content, SEND_TIMEOUT_MS) {
        Ok(sent) => {
            sessions.insert(
                message.chat_id,
                Session {
                    chat_id: message.chat_id,
                    game,
                    owner_user_id: message.sender_user_id,
                    joiner_user_id: None,
                    message_id: sent.get("id").and_then(Value::as_i64).unwrap_or(0),
                    game_id,
                    cleanup_at: None,
                },
            );
        }
        Err(error) => {
            host.warn(&format!("gomoku: 发送棋盘失败：{error}"));
            reply_logged(host, message, &format!("五子棋棋盘发送失败：{error}"));
        }
    }
}

/// 删掉触发建局的那条 `/gomoku` 命令消息。
///
/// 机器人未必对这条消息有删除权限（例如群里不是管理员），失败只记日志、不影响对局。
fn delete_command_message(host: &HostApi, message: &IncomingMessage) {
    if message.id <= 0 {
        return;
    }
    if let Err(error) =
        transport::delete_messages(host, message.chat_id, &[message.id], SEND_TIMEOUT_MS)
    {
        host.warn(&format!(
            "gomoku: 删除 /gomoku 命令消息失败（可能没有权限）chat={} message={}：{error}",
            message.chat_id, message.id
        ));
    }
}

/// 群聊：发一条等待接受的棋盘消息，记录发起人。一个会话只允许一局。
fn begin_group_game(
    host: &HostApi,
    sessions: &mut HashMap<i64, Session>,
    next_game_id: &mut u64,
    message: &IncomingMessage,
) {
    if let Some(existing) = sessions.get(&message.chat_id) {
        let hint = if existing.game.outcome == Outcome::Playing {
            "这个会话已经有一局正在进行了，等它结束再开新局。"
        } else {
            "这个会话有一局刚刚结束，稍等它清理或直接点“开始新对局”。"
        };
        reply_logged(host, message, hint);
        return;
    }
    let game = Game::new();
    let game_id = next_id(next_game_id);
    let black = transport::user_display_name(host, message.sender_user_id)
        .unwrap_or_else(|| transport::fallback_display_name(message.sender_user_id));
    let content = render::rich_content(&View {
        game: game.clone(),
        game_id: game_id.clone(),
        two_player: true,
        black: Some(black),
        white: None,
        joined: false,
    });
    // 以全新的独立消息发出棋盘，不引用命令消息；随后尽量删掉触发它的 /gomoku，
    // 让群里只剩一条可点的棋盘。删除失败（没权限等）不影响棋局。
    match transport::send_content(host, message.chat_id, &content, SEND_TIMEOUT_MS) {
        Ok(sent) => {
            delete_command_message(host, message);
            sessions.insert(
                message.chat_id,
                Session {
                    chat_id: message.chat_id,
                    game,
                    owner_user_id: message.sender_user_id,
                    joiner_user_id: None,
                    message_id: sent.get("id").and_then(Value::as_i64).unwrap_or(0),
                    game_id,
                    cleanup_at: Some(Instant::now() + WAITING_TTL),
                },
            );
        }
        Err(error) => {
            host.warn(&format!("gomoku: 发送群聊棋盘失败：{error}"));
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
    if !session.is_participant(message.sender_user_id) || !session.joined() {
        return;
    }
    let message_id = session.message_id;
    let content = if session.two_player() {
        let Some(side) = session.side_of(message.sender_user_id) else {
            return;
        };
        if session.game.undo_by(side).is_none() {
            reply_logged(host, message, "只能撤回自己刚刚落下的那一手。");
            return;
        }
        session.cleanup_at = None;
        render::rich_content(&session.view(host))
    } else {
        if session.game.undo().is_none() {
            reply_logged(host, message, "还没有可以撤回的落子。");
            return;
        }
        render::rich_content(&session.view(host))
    };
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
    if !session.is_participant(message.sender_user_id) || !session.joined() {
        return;
    }
    let message_id = session.message_id;
    if session.two_player() {
        let Some(side) = session.side_of(message.sender_user_id) else {
            return;
        };
        if !session.game.resign_side(side) {
            reply_logged(host, message, "对局已经结束，发送 /gomoku new 开始新一局。");
            return;
        }
        let outcome = session.game.outcome;
        session.set_outcome(outcome, Instant::now());
    } else if !session.game.resign() {
        reply_logged(host, message, "对局已经结束，发送 /gomoku new 开始新一局。");
        return;
    }
    let content = render::rich_content(&session.view(host));
    edit_or_report(host, message, message_id, &content);
}

fn handle_callback(
    host: &HostApi,
    sessions: &mut HashMap<i64, Session>,
    next_game_id: &mut u64,
    callback: CallbackQuery,
) {
    host.log(
        LogLevel::Debug,
        &format!(
            "gomoku: 收到回调 {:?} chat={} message={} sender={} game={}",
            callback.action,
            callback.chat_id,
            callback.message_id,
            callback.sender_user_id,
            callback.game_id
        ),
    );
    if callback.chat_id == 0 {
        let _ = transport::answer_callback(host, callback.id, "无效的会话。", false);
        return;
    }
    let Some(session) = sessions.get_mut(&callback.chat_id) else {
        host.log(LogLevel::Debug, "gomoku: 回调对应的会话没有活跃棋局");
        let _ = transport::answer_callback(
            host,
            callback.id,
            "这局棋已失效，发送 /gomoku 开始新局。",
            false,
        );
        return;
    };
    if !callback.game_id.is_empty() && callback.game_id != session.game_id {
        let _ = transport::answer_callback(
            host,
            callback.id,
            "这是一条旧棋局消息，请使用最新棋盘。",
            false,
        );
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

    match callback.action {
        CallbackAction::Join => {
            handle_join(host, session, &callback);
            return;
        }
        CallbackAction::Cancel => {
            handle_cancel(host, sessions, &callback);
            return;
        }
        _ => {}
    }
    if session.two_player() && !session.joined() {
        let _ =
            transport::answer_callback(host, callback.id, "请先点击“接受棋局”再加入这局。", false);
        return;
    }
    if !session.is_participant(callback.sender_user_id) {
        let _ = transport::answer_callback(host, callback.id, "你不是这局对弈的参与者。", false);
        return;
    }

    let (toast, content) = match callback.action {
        CallbackAction::Place { row, col } => {
            let placed = if session.two_player() {
                if session.game.outcome != Outcome::Playing {
                    let _ = transport::answer_callback(
                        host,
                        callback.id,
                        "对局已经结束，点击“开始新对局”继续。",
                        false,
                    );
                    return;
                }
                if session.turn_user_id() != Some(callback.sender_user_id) {
                    let _ = transport::answer_callback(
                        host,
                        callback.id,
                        "还没轮到你，等对方落子后再下。",
                        true,
                    );
                    return;
                }
                session.game.place(row, col)
            } else {
                session.game.place_human(row, col)
            };
            match placed {
                Ok(outcome) => {
                    if outcome != Outcome::Playing {
                        session.set_outcome(outcome, Instant::now());
                    }
                    let toast = if session.two_player() {
                        match outcome {
                            Outcome::Playing => "",
                            Outcome::BlackWon => "黑棋五子连珠，获胜！",
                            Outcome::WhiteWon => "白棋五子连珠，获胜！",
                            Outcome::Draw => "棋盘已满，和棋。",
                        }
                    } else {
                        match outcome {
                            Outcome::BlackWon => "五子连珠，你赢了！",
                            Outcome::WhiteWon => "AI 五子连珠，你输了。",
                            Outcome::Draw => "棋盘已满，和棋。",
                            Outcome::Playing => "",
                        }
                    };
                    (toast.to_owned(), render::rich_content(&session.view(host)))
                }
                Err(error) => {
                    let _ = transport::answer_callback(host, callback.id, &error, false);
                    return;
                }
            }
        }
        CallbackAction::New => {
            if session.is_group() {
                if !session.is_participant(callback.sender_user_id) {
                    let _ = transport::answer_callback(
                        host,
                        callback.id,
                        "只有本局参与者可以开始新对局。",
                        false,
                    );
                    return;
                }
                if session.game.outcome == Outcome::Playing {
                    let _ = transport::answer_callback(
                        host,
                        callback.id,
                        "对局还在进行中，结束后才能开新局。",
                        false,
                    );
                    return;
                }
                session.game = Game::new();
                session.cleanup_at = Some(Instant::now() + WAITING_TTL);
                session.joiner_user_id = None;
                session.owner_user_id = callback.sender_user_id;
                session.game_id = next_id(next_game_id);
                (
                    "等待对手接受棋局。".to_owned(),
                    render::rich_content(&session.view(host)),
                )
            } else {
                session.game = Game::new();
                session.game_id = next_id(next_game_id);
                (
                    "新对局开始，你执黑先手。".to_owned(),
                    render::rich_content(&session.view(host)),
                )
            }
        }
        CallbackAction::Undo => {
            let (undone, refused) = if session.two_player() {
                match session.side_of(callback.sender_user_id) {
                    Some(side) => {
                        if session.game.undo_by(side).is_some() {
                            (true, "还没有可以撤回的落子。")
                        } else {
                            (false, "只能撤回自己刚刚落下的那一手。")
                        }
                    }
                    None => (false, "你不是这局对弈的参与者。"),
                }
            } else {
                (session.game.undo().is_some(), "还没有可以撤回的落子。")
            };
            if !undone {
                let _ = transport::answer_callback(host, callback.id, refused, false);
                return;
            }
            session.cleanup_at = None;
            (
                "已撤回上一回合。".to_owned(),
                render::rich_content(&session.view(host)),
            )
        }
        CallbackAction::Resign => {
            let ended = if session.two_player() {
                match session.side_of(callback.sender_user_id) {
                    Some(side) => session.game.resign_side(side),
                    None => false,
                }
            } else {
                session.game.resign()
            };
            if !ended {
                let _ = transport::answer_callback(host, callback.id, "对局已经结束。", false);
                return;
            }
            let outcome = session.game.outcome;
            session.set_outcome(outcome, Instant::now());
            (
                "你已认输，对手获胜。".to_owned(),
                render::rich_content(&session.view(host)),
            )
        }
        CallbackAction::Join | CallbackAction::Cancel => unreachable!(),
    };
    let message_id = session.message_id;
    let _ = transport::answer_callback(host, callback.id, &toast, false);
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

fn handle_join(host: &HostApi, session: &mut Session, callback: &CallbackQuery) {
    if !session.two_player() || session.joined() {
        let text = if !session.two_player() {
            "这局不需要加入。"
        } else {
            "这局已经有人接受了，等它结束再开新局。"
        };
        let _ = transport::answer_callback(host, callback.id, text, false);
        return;
    }
    if callback.sender_user_id == session.owner_user_id {
        let _ =
            transport::answer_callback(host, callback.id, "不能和自己对弈，等别人接受吧。", false);
        return;
    }
    session.joiner_user_id = Some(callback.sender_user_id);
    // 有人接受了，取消“等待接受 60 秒超时”。
    session.cleanup_at = None;
    let content = render::rich_content(&session.view(host));
    let message_id = session.message_id;
    let _ = transport::answer_callback(host, callback.id, "接受成功，你执白棋。", false);
    if message_id > 0
        && let Err(error) = transport::edit_content(
            host,
            callback.chat_id,
            message_id,
            &content,
            SEND_TIMEOUT_MS,
        )
    {
        host.warn(&format!("gomoku: 编辑棋盘失败：{error}"));
    }
}

fn handle_cancel(host: &HostApi, sessions: &mut HashMap<i64, Session>, callback: &CallbackQuery) {
    let Some(session) = sessions.get_mut(&callback.chat_id) else {
        return;
    };
    if session.two_player() && session.joined() && session.game.outcome == Outcome::Playing {
        let _ = transport::answer_callback(
            host,
            callback.id,
            "对局已经开始，不能取消；可以点击“认输”。",
            false,
        );
        return;
    }
    if callback.sender_user_id != session.owner_user_id {
        let _ = transport::answer_callback(host, callback.id, "只有发起人可以取消。", false);
        return;
    }
    let message_id = session.message_id;
    let _ = transport::answer_callback(host, callback.id, "已取消这局。", false);
    sessions.remove(&callback.chat_id);
    if message_id > 0
        && let Err(error) =
            transport::delete_messages(host, callback.chat_id, &[message_id], SEND_TIMEOUT_MS)
    {
        host.warn(&format!("gomoku: 删除棋盘失败：{error}"));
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
    fn group_messages_are_accepted_and_outgoing_ignored() {
        assert!(IncomingMessage::parse(&message_update(-100, "/gomoku", false)).is_some());
        assert!(IncomingMessage::parse(&message_update(42, "/gomoku", true)).is_none());
        assert!(IncomingMessage::parse(&message_update(42, "/gomoku", false)).is_some());
        assert!(IncomingMessage::parse(&message_update(0, "/gomoku", false)).is_none());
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
                game_id: String::new(),
                action: CallbackAction::New,
            })
        );

        let place = base64::engine::general_purpose::STANDARD.encode("gomoku:g7:place:7:7");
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
        let parsed = CallbackQuery::parse(&move_update).unwrap();
        assert_eq!(parsed.game_id, "g7");
        assert_eq!(parsed.action, CallbackAction::Place { row: 7, col: 7 });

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

    fn group_session() -> Session {
        Session {
            chat_id: -100,
            game: Game::new(),
            owner_user_id: 1,
            joiner_user_id: None,
            message_id: 10,
            game_id: "g1".to_owned(),
            cleanup_at: None,
        }
    }

    #[test]
    fn group_session_requires_join_and_alternates_turns() {
        let mut session = group_session();
        assert!(session.two_player());
        assert!(!session.joined());
        assert_eq!(session.turn_user_id(), None);
        assert!(session.is_participant(1));
        assert!(!session.is_participant(2));

        session.joiner_user_id = Some(2);
        assert!(session.is_participant(1));
        assert!(session.is_participant(2));
        assert!(!session.is_participant(3));
        assert_eq!(session.turn_user_id(), Some(1));
        assert_eq!(session.side_of(1), Some(BLACK));
        assert_eq!(session.side_of(2), Some(WHITE));
        assert_eq!(session.side_of(3), None);

        session.game.place(4, 4).unwrap();
        assert_eq!(session.turn_user_id(), Some(2));
        session.game.place(5, 5).unwrap();
        assert_eq!(session.turn_user_id(), Some(1));
    }

    #[test]
    fn finished_group_game_sets_cleanup_deadline() {
        let mut session = group_session();
        session.joiner_user_id = Some(2);
        let now = Instant::now();
        session.set_outcome(Outcome::BlackWon, now);
        assert_eq!(session.cleanup_at, Some(now + FINISHED_TTL));

        session.set_outcome(Outcome::Playing, now);
        assert_eq!(session.cleanup_at, None);
    }

    #[test]
    fn private_session_has_no_cleanup_deadline() {
        let mut session = group_session();
        session.chat_id = 1;
        session.set_outcome(Outcome::BlackWon, Instant::now());
        assert_eq!(session.cleanup_at, None);
        assert!(!session.two_player());
    }

    #[test]
    fn waiting_group_game_has_sixty_second_deadline() {
        let mut session = group_session();
        session.cleanup_at = Some(Instant::now() + WAITING_TTL);
        assert_eq!(WAITING_TTL, Duration::from_secs(60));
        assert!(!session.joined());
        // 接受后等待超时应被清掉（handle_join 负责清），这里只验语义上的两个状态。
        session.joiner_user_id = Some(2);
        session.cleanup_at = None;
        assert!(session.joined());
        assert_eq!(session.cleanup_at, None);
    }

    mod fake_host {
        use std::cell::RefCell;
        use std::ffi::{CStr, CString, c_char, c_void};

        use fuyubot_plugin_api::{
            ABI_VERSION, EventCallbackFn, HostApi, HostApiVTable, MiddlewareCallbackFn, RequestId,
            ServiceHandle, ServiceVTable, SubscriptionHandle, ToolHandle, WaitHandle,
        };
        thread_local! {
            static REPLY: RefCell<CString> = RefCell::new(CString::default());
            static WAIT_PAYLOAD: RefCell<CString> = RefCell::new(CString::default());
            static NEXT_ID: RefCell<u64> = const { RefCell::new(100) };
            /// 每次 simplify_invoke 的 `{"op":…,"args":…}` 载荷。
            pub static OPS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
        }

        pub fn take_ops() -> Vec<String> {
            OPS.with(|ops| std::mem::take(&mut *ops.borrow_mut()))
        }

        fn reply(text: &str) -> *const c_char {
            REPLY.with(|slot| {
                *slot.borrow_mut() = CString::new(text).unwrap_or_default();
                slot.borrow().as_ptr() as *const c_char
            })
        }

        fn read_cstr(value: *const c_char) -> String {
            if value.is_null() {
                return String::new();
            }
            // SAFETY: ABI 保证是 NUL 结尾字符串。
            unsafe { CStr::from_ptr(value) }
                .to_string_lossy()
                .into_owned()
        }

        unsafe extern "C" fn on(
            _h: *mut c_void,
            _e: *const c_char,
            _f: *const c_char,
            _cb: Option<EventCallbackFn>,
            _u: *mut c_void,
        ) -> SubscriptionHandle {
            SubscriptionHandle { id: 1 }
        }
        unsafe extern "C" fn off(_h: *mut c_void, _hnd: SubscriptionHandle) {}
        unsafe extern "C" fn emit(_h: *mut c_void, _e: *const c_char, _p: *const c_char) -> i32 {
            0
        }
        unsafe extern "C" fn register_tool(
            _h: *mut c_void,
            _d: *const c_char,
            _handler: Option<fuyubot_plugin_api::ToolHandlerFn>,
            _u: *mut c_void,
        ) -> ToolHandle {
            ToolHandle { id: 1 }
        }
        unsafe extern "C" fn call_tool(
            _h: *mut c_void,
            _n: *const c_char,
            _i: *const c_char,
        ) -> RequestId {
            RequestId::INVALID
        }
        unsafe extern "C" fn call_tool_result(
            _h: *mut c_void,
            _n: *const c_char,
            _i: *const c_char,
        ) -> *const c_char {
            reply(r#"{"ok":true}"#)
        }
        unsafe extern "C" fn list_tools(_h: *mut c_void) -> *const c_char {
            std::ptr::null()
        }
        unsafe extern "C" fn list_plugins(_h: *mut c_void) -> *const c_char {
            std::ptr::null()
        }
        unsafe extern "C" fn provide(
            _h: *mut c_void,
            _n: *const c_char,
            _v: *const ServiceVTable,
        ) -> ServiceHandle {
            ServiceHandle::INVALID
        }
        unsafe extern "C" fn get(_h: *mut c_void, _n: *const c_char) -> *const ServiceVTable {
            std::ptr::null()
        }
        unsafe extern "C" fn td_invoke(_h: *mut c_void, _m: *const c_char) -> RequestId {
            RequestId::INVALID
        }
        unsafe extern "C" fn td_invoke_simplified(
            _h: *mut c_void,
            _n: *const c_char,
            _p: *const c_char,
        ) -> RequestId {
            RequestId::INVALID
        }
        unsafe extern "C" fn td_execute(_h: *mut c_void, _r: *const c_char) -> *const c_char {
            std::ptr::null()
        }
        unsafe extern "C" fn middleware(
            _h: *mut c_void,
            _s: u32,
            _c: Option<MiddlewareCallbackFn>,
            _u: *mut c_void,
        ) -> fuyubot_plugin_api::MiddlewareHandle {
            fuyubot_plugin_api::MiddlewareHandle::INVALID
        }
        unsafe extern "C" fn wait(_h: *mut c_void, _f: *const c_char, _t: u64) -> WaitHandle {
            WAIT_PAYLOAD.with(|slot| {
                *slot.borrow_mut() =
                    CString::new(r#"{"@type":"simplifyResult","ok":true,"result":{"id":777}}"#)
                        .unwrap();
                WaitHandle {
                    id: 1,
                    matched: 1,
                    _reserved: 0,
                    payload_json: slot.borrow().as_ptr(),
                }
            })
        }
        unsafe extern "C" fn cancel(_h: *mut c_void, _w: WaitHandle) {}
        unsafe extern "C" fn log(_h: *mut c_void, _l: u32, _m: *const c_char) {}
        unsafe extern "C" fn get_config(
            _h: *mut c_void,
            _s: *const c_char,
            _k: *const c_char,
        ) -> *const c_char {
            std::ptr::null()
        }
        unsafe extern "C" fn set_config(
            _h: *mut c_void,
            _k: *const c_char,
            _v: *const c_char,
        ) -> i32 {
            0
        }
        unsafe extern "C" fn simplify_invoke(_h: *mut c_void, op: *const c_char) -> RequestId {
            let op = read_cstr(op);
            OPS.with(|ops| ops.borrow_mut().push(op));
            NEXT_ID.with(|id| {
                *id.borrow_mut() += 1;
                RequestId { id: *id.borrow() }
            })
        }
        unsafe extern "C" fn simplify_invoke_result(
            _h: *mut c_void,
            _o: *const c_char,
        ) -> *const c_char {
            reply(r#"{"@type":"simplifyResult","ok":true}"#)
        }
        unsafe extern "C" fn current_plugin(_h: *mut c_void) -> *const c_char {
            std::ptr::null()
        }
        unsafe extern "C" fn call_service(
            _h: *mut c_void,
            service: *const c_char,
            method: *const c_char,
            input: *const c_char,
        ) -> *const c_char {
            let service = read_cstr(service);
            let method = read_cstr(method);
            let _input = read_cstr(input);
            match (service.as_str(), method.as_str()) {
                ("fuyubot.host.command", "reply") => reply(r#"{"id":777,"chat_id":-100}"#),
                ("fuyubot.host.cache", "get") => reply(r#"{"value":null}"#),
                _ => reply(r#"{"ok":true}"#),
            }
        }
        unsafe extern "C" fn last_error(_h: *mut c_void) -> *const c_char {
            std::ptr::null()
        }
        unsafe extern "C" fn list_services(_h: *mut c_void) -> *const c_char {
            std::ptr::null()
        }
        unsafe extern "C" fn set_config_section(
            _h: *mut c_void,
            _s: *const c_char,
            _k: *const c_char,
            _v: *const c_char,
        ) -> i32 {
            0
        }

        pub fn api() -> HostApi {
            let vtable: &'static HostApiVTable = Box::leak(Box::new(HostApiVTable {
                version: ABI_VERSION,
                size: std::mem::size_of::<HostApiVTable>() as u32,
                host_ctx: std::ptr::null_mut(),
                on: Some(on),
                off: Some(off),
                emit: Some(emit),
                register_tool: Some(register_tool),
                call_tool: Some(call_tool),
                call_tool_result: Some(call_tool_result),
                list_tools: Some(list_tools),
                list_plugins: Some(list_plugins),
                provide_service: Some(provide),
                get_service: Some(get),
                td_invoke: Some(td_invoke),
                td_invoke_simplified: Some(td_invoke_simplified),
                td_execute: Some(td_execute),
                use_middleware: Some(middleware),
                wait_for_update: Some(wait),
                cancel_wait: Some(cancel),
                log: Some(log),
                get_config: Some(get_config),
                set_config: Some(set_config),
                provide_service_shared: Some(provide),
                simplify_invoke: Some(simplify_invoke),
                simplify_invoke_result: Some(simplify_invoke_result),
                current_plugin: Some(current_plugin),
                call_service: Some(call_service),
                last_error: Some(last_error),
                list_services: Some(list_services),
                set_config_section: Some(set_config_section),
            }));
            // SAFETY: vtable 由 Box::leak 保活，布局与 ABI 一致。
            unsafe { HostApi::from_raw(vtable) }.expect("假宿主必须能被解包")
        }
    }

    fn callback(chat_id: i64, message_id: i64, sender: i64, action: &str) -> Value {
        let data = base64::engine::general_purpose::STANDARD.encode(action);
        json!({
            "@type": "updateNewCallbackQuery",
            "id": format!("9{message_id}"),
            "sender_user_id": sender,
            "chat_id": chat_id,
            "message_id": message_id,
            "payload": { "@type": "callbackQueryPayloadData", "data": data },
        })
    }

    fn command(chat_id: i64, message_id: i64, sender: i64, text: &str) -> Value {
        json!({
            "@type": "updateNewMessage",
            "message": {
                "@type": "message",
                "id": message_id,
                "chat_id": chat_id,
                "is_outgoing": false,
                "sender_id": { "@type": "messageSenderUser", "user_id": sender },
                "content": {
                    "@type": "messageText",
                    "text": { "@type": "formattedText", "text": text, "entities": [] }
                }
            }
        })
    }

    #[test]
    fn group_duel_flow_runs_through_the_state_machine() {
        let host = fake_host::api();
        let mut sessions = HashMap::new();
        let mut next_game_id = 1u64;

        // Alice 发起：棋盘消息 id=777，game_id=g1
        handle_update(
            &host,
            &mut sessions,
            &mut next_game_id,
            command(-100, 1, 1001, "/gomoku"),
        );
        let session = sessions.get(&-100).unwrap();
        assert_eq!(session.owner_user_id, 1001);
        assert_eq!(session.joiner_user_id, None);
        assert_eq!(session.message_id, 777);
        assert_eq!(session.game_id, "g1");

        // 发起人不能自己接受
        handle_update(
            &host,
            &mut sessions,
            &mut next_game_id,
            callback(-100, 777, 1001, "gomoku:g1:join"),
        );
        assert_eq!(sessions[&-100].joiner_user_id, None);
        // 别人可以接受
        handle_update(
            &host,
            &mut sessions,
            &mut next_game_id,
            callback(-100, 777, 1002, "gomoku:g1:join"),
        );
        assert_eq!(sessions[&-100].joiner_user_id, Some(1002));
        assert_eq!(sessions[&-100].turn_user_id(), Some(1001));

        // 重复加入无效
        handle_update(
            &host,
            &mut sessions,
            &mut next_game_id,
            callback(-100, 777, 1003, "gomoku:g1:join"),
        );
        assert_eq!(sessions[&-100].joiner_user_id, Some(1002));

        // 白棋先点不算数（还没轮到）
        handle_update(
            &host,
            &mut sessions,
            &mut next_game_id,
            callback(-100, 777, 1002, "gomoku:g1:place:4:4"),
        );
        assert!(sessions[&-100].game.moves.is_empty());

        // 黑棋落子、白棋落子交替
        handle_update(
            &host,
            &mut sessions,
            &mut next_game_id,
            callback(-100, 777, 1001, "gomoku:g1:place:4:4"),
        );
        assert_eq!(sessions[&-100].game.moves.len(), 1);
        handle_update(
            &host,
            &mut sessions,
            &mut next_game_id,
            callback(-100, 777, 1002, "gomoku:g1:place:4:5"),
        );
        assert_eq!(sessions[&-100].game.moves.len(), 2);

        // 白棋可以撤自己刚下的那手，撤回后轮到白棋重落
        handle_update(
            &host,
            &mut sessions,
            &mut next_game_id,
            callback(-100, 777, 1002, "gomoku:g1:undo"),
        );
        assert_eq!(sessions[&-100].game.moves.len(), 1);
        // 黑棋已经落过，不能越权撤掉（最近一手是黑棋时白棋不能撤）
        handle_update(
            &host,
            &mut sessions,
            &mut next_game_id,
            callback(-100, 777, 1002, "gomoku:g1:place:4:5"),
        );
        assert_eq!(sessions[&-100].game.moves.len(), 2);

        // 旧对局 ID 的回调被拒
        handle_update(
            &host,
            &mut sessions,
            &mut next_game_id,
            callback(-100, 777, 1001, "gomoku:g0:place:0:0"),
        );
        assert_eq!(sessions[&-100].game.moves.len(), 2);

        // 黑棋认输 → 白胜，进入 30 秒清理期
        handle_update(
            &host,
            &mut sessions,
            &mut next_game_id,
            callback(-100, 777, 1001, "gomoku:g1:resign"),
        );
        let session = sessions.get(&-100).unwrap();
        assert_eq!(session.game.outcome, Outcome::WhiteWon);
        assert!(session.cleanup_at.is_some());

        // 清理后会话被移除
        let deadline = session.cleanup_at.unwrap() + Duration::from_millis(1);
        reap_expired(&host, &mut sessions, deadline);
        assert!(!sessions.contains_key(&-100));
    }

    #[test]
    fn group_can_restart_after_finish_with_a_new_game_id() {
        let host = fake_host::api();
        let mut sessions = HashMap::new();
        let mut next_game_id = 1u64;
        handle_update(
            &host,
            &mut sessions,
            &mut next_game_id,
            command(-100, 1, 1001, "/gomoku"),
        );
        handle_update(
            &host,
            &mut sessions,
            &mut next_game_id,
            callback(-100, 777, 1002, "gomoku:g1:join"),
        );
        handle_update(
            &host,
            &mut sessions,
            &mut next_game_id,
            callback(-100, 777, 1001, "gomoku:g1:resign"),
        );
        // 结束后由参与者 Bob 开新局：棋盘重新进入等待接受
        handle_update(
            &host,
            &mut sessions,
            &mut next_game_id,
            callback(-100, 777, 1002, "gomoku:g1:new"),
        );
        let session = sessions.get(&-100).unwrap();
        assert_eq!(session.owner_user_id, 1002);
        assert_eq!(session.joiner_user_id, None);
        assert_ne!(session.game_id, "g1");
        assert_eq!(session.game.outcome, Outcome::Playing);
        // 新局重新进入“等待接受”，同样有 60 秒超时。
        assert!(session.cleanup_at.is_some());
    }

    #[test]
    fn second_group_start_is_rejected_while_one_is_active() {
        let host = fake_host::api();
        let mut sessions = HashMap::new();
        let mut next_game_id = 1u64;
        handle_update(
            &host,
            &mut sessions,
            &mut next_game_id,
            command(-100, 1, 1001, "/gomoku"),
        );
        let before = sessions.len();
        handle_update(
            &host,
            &mut sessions,
            &mut next_game_id,
            command(-100, 2, 1002, "/gomoku"),
        );
        assert_eq!(sessions.len(), before);
        assert_eq!(sessions[&-100].owner_user_id, 1001);
    }

    #[test]
    fn group_game_in_progress_cannot_be_reset_by_new_callback() {
        let host = fake_host::api();
        let mut sessions = HashMap::new();
        let mut next_game_id = 1u64;
        handle_update(
            &host,
            &mut sessions,
            &mut next_game_id,
            command(-100, 1, 1001, "/gomoku"),
        );
        handle_update(
            &host,
            &mut sessions,
            &mut next_game_id,
            callback(-100, 777, 1002, "gomoku:g1:join"),
        );
        handle_update(
            &host,
            &mut sessions,
            &mut next_game_id,
            callback(-100, 777, 1001, "gomoku:g1:place:4:4"),
        );
        handle_update(
            &host,
            &mut sessions,
            &mut next_game_id,
            callback(-100, 777, 1001, "gomoku:g1:new"),
        );
        let session = sessions.get(&-100).unwrap();
        assert_eq!(session.game_id, "g1");
        assert_eq!(session.game.moves.len(), 1);
    }

    #[test]
    fn private_game_still_goes_straight_to_play() {
        let host = fake_host::api();
        let mut sessions = HashMap::new();
        let mut next_game_id = 1u64;
        handle_update(
            &host,
            &mut sessions,
            &mut next_game_id,
            command(42, 1, 42, "/gomoku"),
        );
        let session = sessions.get(&42).unwrap();
        assert!(!session.two_player());
        assert!(session.joined());
        handle_update(
            &host,
            &mut sessions,
            &mut next_game_id,
            callback(42, 777, 42, "gomoku:g1:place:4:4"),
        );
        assert_eq!(sessions[&42].game.moves.len(), 2);
    }

    #[test]
    fn group_board_is_sent_as_new_message_and_command_message_is_deleted() {
        let host = fake_host::api();
        let mut sessions = HashMap::new();
        let mut next_game_id = 1u64;
        fake_host::take_ops();
        handle_update(
            &host,
            &mut sessions,
            &mut next_game_id,
            command(-100, 1, 1001, "/gomoku"),
        );
        let ops = fake_host::take_ops();
        let parsed: Vec<Value> = ops
            .iter()
            .map(|op| serde_json::from_str(op).unwrap())
            .collect();
        // 发棋盘：send_message，且不带 reply_to / reply_to_message_id。
        let send = parsed
            .iter()
            .find(|op| op["op"] == "send_message")
            .expect("应调用 send_message 发棋盘");
        assert_eq!(send["op"], "send_message");
        assert_eq!(send["args"]["chat_id"], -100);
        assert!(send["args"].get("reply_to").is_none());
        assert!(send["args"].get("reply_to_message_id").is_none());
        assert_eq!(
            send["args"]["input_message_content"]["@type"],
            "inputMessageRichMessage"
        );
        // 删除触发建局的 /gomoku 命令消息（message_id=1）。
        let delete = parsed
            .iter()
            .find(|op| op["op"] == "delete_messages")
            .expect("应删除 /gomoku 命令消息");
        assert_eq!(delete["op"], "delete_messages");
        assert_eq!(delete["args"]["chat_id"], -100);
        assert_eq!(delete["args"]["message_ids"], json!([1]));
        assert_eq!(delete["args"]["revoke"], true);
        // 棋盘有自己的新 message_id，不是命令消息的 id。
        assert_eq!(sessions[&-100].message_id, 777);
    }

    #[test]
    fn unaccepted_group_game_is_reaped_after_sixty_seconds() {
        let host = fake_host::api();
        let mut sessions = HashMap::new();
        let mut next_game_id = 1u64;
        handle_update(
            &host,
            &mut sessions,
            &mut next_game_id,
            command(-100, 1, 1001, "/gomoku"),
        );
        let session = sessions.get(&-100).unwrap();
        let deadline = session.cleanup_at.expect("等待接受应有超时");
        assert!(!session.joined());
        // 59 秒时还在
        reap_expired(&host, &mut sessions, deadline - Duration::from_secs(1));
        assert!(sessions.contains_key(&-100));
        // 到点后棋盘与会话一起被清掉
        fake_host::take_ops();
        reap_expired(&host, &mut sessions, deadline);
        assert!(!sessions.contains_key(&-100));
        let ops = fake_host::take_ops();
        let delete: Value = serde_json::from_str(&ops[0]).unwrap();
        assert_eq!(delete["op"], "delete_messages");
        assert_eq!(delete["args"]["message_ids"], json!([777]));
    }

    #[test]
    fn accepting_cancels_the_waiting_timeout() {
        let host = fake_host::api();
        let mut sessions = HashMap::new();
        let mut next_game_id = 1u64;
        handle_update(
            &host,
            &mut sessions,
            &mut next_game_id,
            command(-100, 1, 1001, "/gomoku"),
        );
        assert!(sessions[&-100].cleanup_at.is_some());
        handle_update(
            &host,
            &mut sessions,
            &mut next_game_id,
            callback(-100, 777, 1002, "gomoku:g1:join"),
        );
        // 接受了就不再有“等待接受 60 秒”的清理时间
        assert_eq!(sessions[&-100].cleanup_at, None);
        // 即使推进很久，对局仍保留（对弈进行中没有超时）
        reap_expired(
            &host,
            &mut sessions,
            Instant::now() + Duration::from_secs(3600),
        );
        assert!(sessions.contains_key(&-100));
    }
}
