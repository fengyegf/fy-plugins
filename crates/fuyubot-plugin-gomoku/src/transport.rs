//! 宿主通信：命令回复走 `fuyubot.host.command.reply`，编辑富消息走 simplify。

use fuyubot_plugin_api::{HostApi, HostExt};
use serde_json::{Value, json};
use thiserror::Error;

const COMMAND_SERVICE: &str = "fuyubot.host.command";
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
}
