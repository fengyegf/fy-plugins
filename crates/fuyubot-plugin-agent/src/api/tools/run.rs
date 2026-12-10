//! `fengyegf.agent.run`：单轮对话或持久任务（默认 task）。

use serde_json::{Value, json};

use crate::PluginState;
use crate::agent::{TaskBudget, TaskRequest};
use crate::core::{AgentError, AgentResult, RunMode};

use super::{TurnArgs, direct_messages, parse_args, turn_value};

/// 工具名。
pub const NAME: &str = "fengyegf.agent.run";

/// 工具说明（注册到宿主工具表）。
pub const DESCRIPTION: &str = "真 Agent：默认 mode=task，建立持久任务，按计划执行工具、\
     运行时校验完成并写轨迹；mode=single 只跑一轮普通对话。loop / agent 是 task 的兼容别名。";

/// 入参 schema。
pub fn schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "prompt": { "type": "string" },
            "session": { "type": "string" },
            "chat_id": { "type": "integer" },
            "topic_id": { "type": "integer" },
            "system": { "type": "string" },
            "model": { "type": "string" },
            "max_tokens": { "type": "integer" },
            "acceptance": { "type": "string" },
            "mode": { "type": "string", "enum": ["single", "task", "loop", "agent"] },
            "max_turns": { "type": "integer" },
            "budget": { "type": "object" }
        },
        "required": ["prompt"],
        "additionalProperties": false
    })
}

/// 处理：有 chat_id 走循环；没有时退化成一次直通（没有历史可迭代）。
pub fn handle(state: &PluginState, input: &Value) -> AgentResult<Value> {
    let args: TurnArgs = parse_args(input)?;
    let prompt = args.prompt()?;
    let mode = match args
        .mode
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        None => RunMode::Agent,
        Some(text) => RunMode::parse(text).ok_or_else(|| {
            AgentError::BadRequest(format!(
                "未知 mode：{text}（只认 single / task / loop / agent）"
            ))
        })?,
    };

    let Some(key) = args.key() else {
        let completion = state.engine.complete_messages(
            direct_messages(state, &args, prompt),
            args.model.as_deref(),
            args.max_tokens,
        )?;
        return Ok(json!({
            "ok": true,
            "session": Value::Null,
            "reply": completion.content,
            "turns": 1,
            "usage": completion.usage,
        }));
    };

    if mode == RunMode::Single {
        let max_turns = args.max_turns.map(|turns| turns.max(1));
        let request = args.request(key, prompt);
        let outcome = state.engine.run(&state.store, &request, mode, max_turns)?;
        return Ok(turn_value(outcome, true));
    }

    let mut budget = TaskBudget::default();
    budget.merge_json(args.budget.as_ref());
    let request = TaskRequest {
        key,
        session_id: super::clean(args.session.as_deref()),
        goal: prompt.to_owned(),
        acceptance: super::clean(args.acceptance.as_deref()).unwrap_or_default(),
        origin_message_id: None,
        system_prompt: super::clean(args.system.as_deref()),
        model: super::clean(args.model.as_deref()),
        max_tokens: args.max_tokens,
        budget,
        resume: None,
        user_input: None,
    };
    let outcome = state.engine.run_task(&state.store, request)?;
    let mut task = serde_json::to_value(&outcome.task)
        .map_err(|error| AgentError::Store(format!("序列化任务失败：{error}")))?;
    task["reply"] = json!(outcome.reply);
    task["stop_reason"] = json!(outcome.stop_reason);
    Ok(json!({
        "ok": true,
        "task_id": outcome.task.id,
        "status": outcome.task.status,
        "reply": outcome.reply,
        "stop_reason": outcome.stop_reason,
        "task": task,
    }))
}
