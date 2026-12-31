//! 五子棋插件。
//!
//! 只用 Telegram 原生富文本消息：10×10 表格棋盘、状态引用块、可展开棋谱和
//! 棋盘单元格回调按钮。私聊里和 AI 下棋；群聊里发起一局、由另一人点击
//! “接受棋局”后双方轮流落子。

pub mod game;
pub mod render;
pub mod transport;
pub mod worker;

use fuyubot_plugin_api::{HostApi, HostExt, Plugin, Subscription, define_plugin};

use crate::worker::Worker;

const COMMAND_PAYLOAD: &str = r#"{
  "name": "gomoku",
  "description": "五子棋：私聊与 AI 对弈，群里可两人轮流落子",
  "role": "user",
  "scopes": ["private", "group"],
  "hidden": false
}"#;

struct GomokuPlugin {
    host: HostApi,
    subscriptions: Vec<Subscription>,
    worker: Option<Worker>,
}

impl Plugin for GomokuPlugin {
    fn init(host: HostApi) -> Result<Self, String> {
        Ok(Self {
            host,
            subscriptions: Vec::new(),
            worker: None,
        })
    }

    fn start(&mut self, _config_json: &str) -> Result<(), String> {
        let worker = Worker::start(self.host)?;
        let sender = worker.sender_ptr();
        let message_sub = self
            .host
            .subscribe_json("updateNewMessage", None, worker::on_update, sender)
            .ok_or_else(|| "订阅 updateNewMessage 失败".to_owned())?;
        let callback_sub = self
            .host
            .subscribe_json("updateNewCallbackQuery", None, worker::on_update, sender)
            .ok_or_else(|| "订阅 updateNewCallbackQuery 失败".to_owned())?;

        self.subscriptions = vec![message_sub, callback_sub];
        self.worker = Some(worker);
        register_command(&self.host);
        self.host.info("gomoku: 已启动（私聊 AI / 群聊双人）");
        Ok(())
    }

    fn stop(&mut self) {
        // 先退订，回调不再投递，再让 worker 退出并 join。
        self.subscriptions.clear();
        self.worker = None;
        self.host.info("gomoku: 已停止");
    }

    fn display_name() -> &'static str {
        "五子棋"
    }

    fn description() -> &'static str {
        "私聊与 AI 下五子棋，群里两人轮流落子"
    }
}

fn register_command(host: &HostApi) {
    match host.call_service("fuyubot.host.commands", "register", COMMAND_PAYLOAD) {
        Ok(reply) if reply_ok(&reply) => {
            host.info(&format!("gomoku: 已登记命令 /gomoku（{reply}）"))
        }
        Ok(reply) => host.warn(&format!("gomoku: 命令表拒绝登记 /gomoku（{reply}）")),
        Err(error) => host.warn(&format!("gomoku: 登记 /gomoku 失败：{error}")),
    }
}

fn reply_ok(reply: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(reply)
        .ok()
        .and_then(|value| value.get("ok").and_then(serde_json::Value::as_bool))
        .unwrap_or(false)
}

define_plugin!(GomokuPlugin, "fengyegf.gomoku");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_is_registered_for_private_and_group_chats() {
        let value: serde_json::Value = serde_json::from_str(COMMAND_PAYLOAD).unwrap();
        assert_eq!(value["name"], "gomoku");
        assert_eq!(value["role"], "user");
        assert_eq!(value["scopes"], serde_json::json!(["private", "group"]));
        assert_eq!(value["hidden"], false);
    }

    #[test]
    fn only_explicit_ok_counts_as_registration_success() {
        assert!(reply_ok(r#"{"ok":true,"name":"gomoku"}"#));
        assert!(!reply_ok(r#"{"error":"exists"}"#));
        assert!(!reply_ok(""));
    }
}
