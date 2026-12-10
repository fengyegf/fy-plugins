//! `fengyegf.agent.task`：持久任务（start / list / get / cancel / resume）。

use serde::Deserialize;
use serde_json::{Value, json};

use crate::PluginState;
use crate::agent::{TaskBudget, TaskRequest};
use crate::core::{AgentError, AgentResult, ChatKey};

use super::{clean, parse_args};

/// 工具名。
pub const NAME: &str = "fengyegf.agent.task";

/// 工具说明。
pub const DESCRIPTION: &str = "真 Agent 的持久任务接口：start 建立一个多步任务并执行；\
list / get 查看状态、计划与轨迹；cancel 取消；resume 从落盘状态继续。\
任务由运行时推进步骤、执行工具、校验完成并记录证据。";

/// 入参 schema。
pub fn schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "action": { "type": "string", "enum": ["start", "list", "get", "cancel", "resume"] },
            "id": { "type": "string", "description": "任务 id（get / cancel / resume）" },
            "task_id": { "type": "string", "description": "id 的别名" },
            "goal": { "type": "string", "description": "start 的任务目标" },
            "acceptance": { "type": "string", "description": "可选：验收条件" },
            "chat_id": { "type": "integer" },
            "topic_id": { "type": "integer" },
            "session": { "type": "string", "description": "已有会话 id；给了它时可省略 chat_id" },
            "message_id": { "type": "integer", "description": "来源消息 id（可选）" },
            "input": { "type": "string", "description": "resume 时用户补充的回答" },
            "system": { "type": "string", "description": "本次任务覆盖系统提示词" },
            "model": { "type": "string" },
            "max_tokens": { "type": "integer" },
            "limit": { "type": "integer", "description": "list 最多返回多少个，默认 20" },
            "budget": {
                "type": "object",
                "properties": {
                    "max_steps": { "type": "integer" },
                    "max_tool_calls": { "type": "integer" },
                    "max_seconds": { "type": "integer" },
                    "max_tokens": { "type": "integer" },
                    "max_consecutive_failures": { "type": "integer" },
                    "verify": { "type": "boolean" },
                    "allowed_tools": { "type": "array", "items": { "type": "string" } }
                },
                "additionalProperties": false
            }
        },
        "required": ["action"],
        "additionalProperties": false
    })
}

/// 入参。
#[derive(Debug, Clone, Default, Deserialize)]
struct TaskArgs {
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    task_id: Option<String>,
    #[serde(default)]
    goal: Option<String>,
    #[serde(default)]
    acceptance: Option<String>,
    #[serde(default)]
    chat_id: Option<i64>,
    #[serde(default)]
    topic_id: Option<i32>,
    #[serde(default)]
    session: Option<String>,
    #[serde(default)]
    message_id: Option<i64>,
    #[serde(default)]
    input: Option<String>,
    #[serde(default)]
    system: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    max_tokens: Option<u32>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    budget: Option<Value>,
}

impl TaskArgs {
    fn action(&self) -> AgentResult<&str> {
        self.action
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .ok_or_else(|| AgentError::BadRequest("缺少 action".to_owned()))
    }

    fn id(&self) -> AgentResult<&str> {
        self.id
            .as_deref()
            .or(self.task_id.as_deref())
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .ok_or_else(|| AgentError::BadRequest("缺少 id（任务 id）".to_owned()))
    }

    fn session(&self) -> Option<String> {
        clean(self.session.as_deref())
    }

    fn budget(&self) -> TaskBudget {
        let mut budget = TaskBudget::default();
        budget.merge_json(self.budget.as_ref());
        budget
    }
}

/// 处理。
pub fn handle(state: &PluginState, input: &Value) -> AgentResult<Value> {
    let args: TaskArgs = parse_args(input)?;
    match args.action()?.to_ascii_lowercase().as_str() {
        "start" => start(state, &args),
        "list" | "ls" => list(state, &args),
        "get" | "status" => get(state, &args),
        "cancel" | "stop" => cancel(state, &args),
        "resume" | "continue" => resume(state, &args),
        other => Err(AgentError::BadRequest(format!(
            "未知 action：{other}（只认 start / list / get / cancel / resume）"
        ))),
    }
}

fn start(state: &PluginState, args: &TaskArgs) -> AgentResult<Value> {
    let request = task_request(state, args)?;
    run(state, request)
}

fn resume(state: &PluginState, args: &TaskArgs) -> AgentResult<Value> {
    let id = args.id()?;
    let task = state
        .tasks
        .load(id)?
        .ok_or_else(|| AgentError::BadRequest(format!("任务 {id} 不存在")))?;
    let request = TaskRequest {
        key: ChatKey::new(task.chat_id, task.topic_id),
        session_id: Some(task.session_id.clone()).filter(|id| !id.trim().is_empty()),
        goal: task.goal.clone(),
        acceptance: task.acceptance.clone(),
        origin_message_id: task.origin_message_id,
        system_prompt: clean(args.system.as_deref()),
        model: clean(args.model.as_deref()),
        max_tokens: args.max_tokens,
        budget: task.budget.clone(),
        resume: Some(id.to_owned()),
        user_input: clean(args.input.as_deref()),
    };
    run(state, request)
}

fn run(state: &PluginState, request: TaskRequest) -> AgentResult<Value> {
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

fn list(state: &PluginState, args: &TaskArgs) -> AgentResult<Value> {
    let tasks = state
        .tasks
        .list(args.chat_id, args.limit.unwrap_or(20).clamp(1, 200))?;
    Ok(json!({ "ok": true, "count": tasks.len(), "tasks": tasks }))
}

fn get(state: &PluginState, args: &TaskArgs) -> AgentResult<Value> {
    let id = args.id()?;
    let task = state
        .tasks
        .load(id)?
        .ok_or_else(|| AgentError::BadRequest(format!("任务 {id} 不存在")))?;
    let trace = state.tasks.trace_tail(id, 50)?;
    Ok(json!({ "ok": true, "task": task, "trace": trace }))
}

fn cancel(state: &PluginState, args: &TaskArgs) -> AgentResult<Value> {
    let id = args.id()?;
    let task = state.tasks.cancel(id, "用户 / 调用方取消")?;
    Ok(json!({ "ok": true, "task": task }))
}

fn task_request(state: &PluginState, args: &TaskArgs) -> AgentResult<TaskRequest> {
    let goal = clean(args.goal.as_deref())
        .ok_or_else(|| AgentError::BadRequest("start 需要 goal（非空任务目标）".to_owned()))?;
    let session = args.session();
    let chat_id = match (args.chat_id, session.as_deref()) {
        (Some(chat_id), _) => chat_id,
        (None, Some(id)) => state
            .store
            .find(id)?
            .map(|session| session.chat_id)
            .ok_or_else(|| AgentError::BadRequest(format!("会话 {id} 不存在")))?,
        (None, None) => {
            return Err(AgentError::BadRequest(
                "start 需要 chat_id 或 session".to_owned(),
            ));
        }
    };
    Ok(TaskRequest {
        key: ChatKey::new(chat_id, args.topic_id),
        session_id: session,
        goal,
        acceptance: clean(args.acceptance.as_deref()).unwrap_or_default(),
        origin_message_id: args.message_id,
        system_prompt: clean(args.system.as_deref()),
        model: clean(args.model.as_deref()),
        max_tokens: args.max_tokens,
        budget: args.budget(),
        resume: None,
        user_input: None,
    })
}
