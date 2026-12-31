//! 宿主通信：命令回复走 `fuyubot.host.command.reply`，编辑富消息走 simplify。

use fuyubot_plugin_api::{HostApi, HostExt};
use serde_json::{Value, json};
use thiserror::Error;

const COMMAND_SERVICE: &str = "fuyubot.host.command";
const CACHE_SERVICE: &str = "fuyubot.host.cache";
const USER_TIMEOUT_MS: u64 = 5_000;
const SYNTHETIC_REQUEST_BASE: u64 = 1 << 48;
const SIMPLIFY_REQUEST_BASE: u64 = 1 << 49;
const WAIT_MARGIN_MS: u64 = 5_000;

#[derive(Debug, Error)]
pub enum Error {
    #[error("调用宿主失败：{0}")]
    Host(String),
    #[error("等待 TDLib 响应超时")]
    Timeout,
    #[error("TDLib 拒绝（{code}）：{message}")]
    Td { code: String, message: String },
    #[error("响应不是合法 JSON：{0}")]
    Json(String),
}

pub type Result<T> = std::result::Result<T, Error>;

pub fn text_content(text: &str) -> Value {
    json!({
        "@type": "inputMessageText",
        "text": { "@type": "formattedText", "text": text, "entities": [] },
    })
}

pub fn command_input(chat_id: i64, message_id: i64, timeout_ms: u64, content: &Value) -> Value {
    json!({
        "chat_id": chat_id,
        "message_id": message_id,
        "timeout_ms": timeout_ms,
        "payload": { "input_message_content": content },
    })
}

pub fn reply_content(
    host: &HostApi,
    chat_id: i64,
    message_id: i64,
    content: &Value,
    timeout_ms: u64,
) -> Result<Value> {
    let input = command_input(chat_id, message_id, timeout_ms, content).to_string();
    let raw = host
        .call_service(COMMAND_SERVICE, "reply", &input)
        .map_err(|error| Error::Host(error.to_string()))?;
    parse_td_response(&raw)
}

pub fn reply_plain(
    host: &HostApi,
    chat_id: i64,
    message_id: i64,
    text: &str,
    timeout_ms: u64,
) -> Result<Value> {
    reply_content(host, chat_id, message_id, &text_content(text), timeout_ms)
}

/// 以一条全新的普通消息发送内容（不引用、不回复任何命令消息）。
///
/// 走 simplify 的 `send_message`：没有 `reply_to`，棋盘就是群里独立的一条消息。
pub fn send_content(
    host: &HostApi,
    chat_id: i64,
    content: &Value,
    timeout_ms: u64,
) -> Result<Value> {
    let op = json!({
        "op": "send_message",
        "args": {
            "chat_id": chat_id,
            "input_message_content": content,
            "timeout_ms": timeout_ms,
        },
    });
    let request = host
        .simplify_invoke_json(op)
        .map_err(|error| Error::Host(error.to_string()))?;
    if (SYNTHETIC_REQUEST_BASE..SIMPLIFY_REQUEST_BASE).contains(&request.id) {
        return Ok(Value::Null);
    }
    let filter = json!({
        "event_type": "response",
        "request_id": request.id,
    });
    let response = host
        .wait_for_update_json(filter, timeout_ms.saturating_add(WAIT_MARGIN_MS))
        .ok_or(Error::Timeout)?;
    parse_simplify_response(response)
}

pub fn edit_content(
    host: &HostApi,
    chat_id: i64,
    message_id: i64,
    content: &Value,
    timeout_ms: u64,
) -> Result<Option<Value>> {
    let op = json!({
        "op": "edit_message_text",
        "args": {
            "chat_id": chat_id,
            "message_id": message_id,
            "input_message_content": content,
            "timeout_ms": timeout_ms,
        },
    });
    let request = host
        .simplify_invoke_json(op)
        .map_err(|error| Error::Host(error.to_string()))?;
    if (SYNTHETIC_REQUEST_BASE..SIMPLIFY_REQUEST_BASE).contains(&request.id) {
        return Ok(None);
    }
    let filter = json!({
        "event_type": "response",
        "request_id": request.id,
    });
    let response = host
        .wait_for_update_json(filter, timeout_ms.saturating_add(WAIT_MARGIN_MS))
        .ok_or(Error::Timeout)?;
    parse_simplify_response(response).map(Some)
}

pub fn answer_callback(
    host: &HostApi,
    callback_query_id: i64,
    text: &str,
    show_alert: bool,
) -> Result<()> {
    host.invoke_value(
        "answerCallbackQuery",
        json!({
            "callback_query_id": callback_query_id,
            "text": text,
            "show_alert": show_alert,
            "url": "",
            "cache_time": 0,
        }),
    )
    .map(|_| ())
    .map_err(|error| Error::Host(error.to_string()))
}

/// 删除消息（群聊对局结束后清理棋盘）。`revoke=true` 让所有成员都看不到。
pub fn delete_messages(
    host: &HostApi,
    chat_id: i64,
    message_ids: &[i64],
    timeout_ms: u64,
) -> Result<()> {
    if message_ids.is_empty() {
        return Ok(());
    }
    let op = json!({
        "op": "delete_messages",
        "args": {
            "chat_id": chat_id,
            "message_ids": message_ids,
            "revoke": true,
            "timeout_ms": timeout_ms,
        },
    });
    let request = host
        .simplify_invoke_json(op)
        .map_err(|error| Error::Host(error.to_string()))?;
    if (SYNTHETIC_REQUEST_BASE..SIMPLIFY_REQUEST_BASE).contains(&request.id) {
        return Ok(());
    }
    let filter = json!({
        "event_type": "response",
        "request_id": request.id,
    });
    let response = host
        .wait_for_update_json(filter, timeout_ms.saturating_add(WAIT_MARGIN_MS))
        .ok_or(Error::Timeout)?;
    parse_simplify_response(response).map(|_| ())
}

/// 用户展示名：先问宿主缓存（纯内存），未命中再发 `getUser`。
///
/// 取不到就返回 `None`，由调用方退回 `用户<id>`，绝不因为取名字拖垮棋局。
pub fn user_display_name(host: &HostApi, user_id: i64) -> Option<String> {
    let input = json!({ "kind": "user", "id": user_id }).to_string();
    if let Ok(raw) = host.call_service(CACHE_SERVICE, "get", &input)
        && let Ok(value) = serde_json::from_str::<Value>(&raw)
        && let Some(user) = value.get("value").filter(|value| !value.is_null())
        && let Some(name) = display_name_from_user(user)
    {
        return Some(name);
    }

    let op = json!({
        "op": "invoke",
        "args": {
            "request": { "@type": "getUser", "user_id": user_id },
            "timeout_ms": USER_TIMEOUT_MS,
        },
    });
    let request = host.simplify_invoke_json(op).ok()?;
    if (SYNTHETIC_REQUEST_BASE..SIMPLIFY_REQUEST_BASE).contains(&request.id) {
        return None;
    }
    let filter = json!({
        "event_type": "response",
        "request_id": request.id,
    });
    let response = host.wait_for_update_json(filter, USER_TIMEOUT_MS + WAIT_MARGIN_MS)?;
    let envelope = response
        .get("extra")
        .filter(|extra| extra.get("ok").is_some())
        .unwrap_or(&response);
    if envelope.get("ok").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let user = envelope.get("result")?;
    display_name_from_user(user)
}

/// 从 TDLib 的 user 对象里拼展示名：昵称优先 → 主用户名 → None。
fn display_name_from_user(user: &Value) -> Option<String> {
    let first = user
        .get("first_name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    let last = user
        .get("last_name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    let full = format!("{first} {last}").trim().to_owned();
    if !full.is_empty() {
        return Some(full);
    }
    user.get("usernames")
        .and_then(|usernames| usernames.get("active_usernames"))
        .and_then(Value::as_array)
        .and_then(|list| list.first())
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .map(|name| format!("@{name}"))
}

/// 取不到昵称时的兜底显示名。
pub fn fallback_display_name(user_id: i64) -> String {
    format!("用户{user_id}")
}

fn parse_td_response(raw: &str) -> Result<Value> {
    let value: Value = serde_json::from_str(raw).map_err(|error| Error::Json(error.to_string()))?;
    if value.get("@type").and_then(Value::as_str) == Some("error") {
        return Err(td_error(&value));
    }
    Ok(value)
}

fn parse_simplify_response(value: Value) -> Result<Value> {
    let envelope = if value.get("ok").is_some() {
        &value
    } else if let Some(extra) = value.get("extra").filter(|extra| extra.get("ok").is_some()) {
        extra
    } else {
        return Ok(value);
    };
    if envelope.get("ok").and_then(Value::as_bool).unwrap_or(false) {
        return Ok(envelope.get("result").cloned().unwrap_or(Value::Null));
    }
    let error = envelope.get("error").cloned().unwrap_or(Value::Null);
    Err(Error::Td {
        code: error
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_owned(),
        message: error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("未提供错误信息")
            .to_owned(),
    })
}

fn td_error(value: &Value) -> Error {
    let code = match value.get("code") {
        Some(Value::Number(code)) => code.to_string(),
        Some(Value::String(code)) => code.clone(),
        _ => "unknown".to_owned(),
    };
    Error::Td {
        code,
        message: value
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("未提供错误信息")
            .to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_payload_keeps_reply_decision_in_host() {
        let content = text_content("hi");
        let input = command_input(777, 42, 30_000, &content);
        assert_eq!(input["chat_id"], 777);
        assert_eq!(input["message_id"], 42);
        assert_eq!(input["payload"]["input_message_content"], content);
        assert!(input["payload"].get("reply_to").is_none());
        assert!(input["payload"].get("chat_id").is_none());
    }

    #[test]
    fn simplify_envelope_reports_result_and_error() {
        let ok = parse_simplify_response(json!({
            "@type": "simplifyResult",
            "ok": true,
            "result": { "id": 9 },
        }))
        .unwrap();
        assert_eq!(ok["id"], 9);

        let error = parse_simplify_response(json!({
            "@type": "simplifyResult",
            "ok": false,
            "error": { "code": "tdlib", "message": "bad rich message" },
        }))
        .unwrap_err();
        assert!(matches!(
            error,
            Error::Td { ref code, ref message }
                if code == "tdlib" && message == "bad rich message"
        ));
    }

    #[test]
    fn display_name_prefers_full_name_then_username() {
        assert_eq!(
            display_name_from_user(&json!({
                "first_name": "Alice",
                "last_name": "Chen",
                "usernames": { "active_usernames": ["alice"] },
            })),
            Some("Alice Chen".to_owned())
        );
        assert_eq!(
            display_name_from_user(&json!({
                "first_name": " ",
                "usernames": { "active_usernames": ["bob_tg"] },
            })),
            Some("@bob_tg".to_owned())
        );
        assert_eq!(display_name_from_user(&json!({ "id": 7 })), None);
        assert_eq!(fallback_display_name(7), "用户7");
    }
}
