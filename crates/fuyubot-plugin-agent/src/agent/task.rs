//! 持久任务运行时：任务状态、计划、预算、轨迹与完成协议。
//!
//! 这里不放网关调用，只放“一个任务是什么、做到哪一步、花了多少、留下了什么证据”。
//! 真正跑循环的是 [`crate::agent::engine`]；把这些类型独立出来，任务文件、命令和
//! API 才能共用同一份契约。
//!
//! 设计原则：
//!
//! - **任务是唯一真相源**：`task.json` 保存目标 / 状态 / 计划 / 预算 / 结果；
//! - **轨迹是追加日志**：`trace.jsonl` 逐条记录模型输出、工具调用、工具结果和决策，
//!   进程重启后仍能恢复；
//! - **完成由运行时判定**：模型只能通过控制工具提交 `done`，运行时要检查结果、
//!   证据和预算，并可选地再跑一次独立校验；
//! - **所有路径都限宽**：工具结果、轨迹摘要、计划文本都按字符截断，避免长任务把
//!   上下文撑爆。

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::core::{AgentError, AgentResult, ChatKey, Config, consts};

use super::completion::ProtocolKind;

/// 模型每轮必须调用的控制工具名（不注册到宿主，只在任务模式动态注入）。
pub const CONTROL_TOOL: &str = "fengyegf.agent.control";
/// 控制工具说明。
pub const CONTROL_DESCRIPTION: &str = "任务控制。每轮结束前必须调用一次：continue 继续执行下一步；\
done 提交最终结果；need_user 需要用户补充信息；failed 确认无法完成。\
运行时用这个决定推进任务，不解析自然语言里的“完成了”。";
/// 轨迹文件最多保留的事件数（超出后从最旧的截断）。
pub const TRACE_MAX_EVENTS: usize = 2_000;
/// 单条轨迹事件的文本上限。
pub const TRACE_TEXT_MAX_CHARS: usize = 4_000;

static TASK_SEQ: AtomicU64 = AtomicU64::new(0);

/// 任务状态机。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Pending,
    Running,
    WaitingUser,
    Verifying,
    Completed,
    Failed,
    Cancelled,
    Blocked,
}

impl Default for TaskStatus {
    fn default() -> Self {
        Self::Pending
    }
}

impl TaskStatus {
    /// 稳定字符串。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::WaitingUser => "waiting_user",
            Self::Verifying => "verifying",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Blocked => "blocked",
        }
    }

    /// 是否终态。
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Cancelled | Self::Blocked
        )
    }
}

/// 计划步骤状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Pending,
    InProgress,
    Done,
    Failed,
    Skipped,
}

impl Default for StepStatus {
    fn default() -> Self {
        Self::Pending
    }
}

impl StepStatus {
    /// 稳定字符串。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "in_progress",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
        }
    }
}

/// 一条计划步骤。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanStep {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub status: StepStatus,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub evidence: Vec<String>,
}

impl PlanStep {
    /// 新建一个待执行步骤。
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            status: StepStatus::Pending,
            detail: String::new(),
            evidence: Vec::new(),
        }
    }
}

/// 单个任务的硬边界。0 表示该维度不设限。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskBudget {
    /// 最多推进多少步（每步 = 一次“模型输出 + 工具执行 + 控制决定”）。
    pub max_steps: u32,
    /// 最多执行多少个工具调用。
    pub max_tool_calls: u32,
    /// 最长墙钟时间（秒）。
    pub max_seconds: u64,
    /// 最多消耗多少 token（所有模型调用的总和）。
    pub max_tokens: u64,
    /// 连续失败多少次后终止任务。
    pub max_consecutive_failures: u32,
    /// `done` 后是否再跑一次独立校验。
    pub verify: bool,
    /// 只允许这些工具（精确名或 `前缀*`）；空 = 不限制。
    pub allowed_tools: Vec<String>,
}

impl Default for TaskBudget {
    fn default() -> Self {
        Self {
            max_steps: consts::TASK_MAX_STEPS,
            max_tool_calls: consts::TASK_MAX_TOOL_CALLS,
            max_seconds: consts::TASK_MAX_SECONDS,
            max_tokens: consts::TASK_MAX_TOKENS,
            max_consecutive_failures: consts::TASK_MAX_CONSECUTIVE_FAILURES,
            verify: true,
            allowed_tools: Vec::new(),
        }
    }
}

impl TaskBudget {
    /// 从 JSON 入参合并（只覆盖给了的字段）。
    pub fn merge_json(&mut self, value: Option<&Value>) {
        let Some(Value::Object(fields)) = value else {
            return;
        };
        if let Some(v) = fields.get("max_steps").and_then(Value::as_u64) {
            self.max_steps = v.min(1_000) as u32;
        }
        if let Some(v) = fields.get("max_tool_calls").and_then(Value::as_u64) {
            self.max_tool_calls = v.min(10_000) as u32;
        }
        if let Some(v) = fields.get("max_seconds").and_then(Value::as_u64) {
            self.max_seconds = v.min(86_400);
        }
        if let Some(v) = fields.get("max_tokens").and_then(Value::as_u64) {
            self.max_tokens = v.min(10_000_000);
        }
        if let Some(v) = fields
            .get("max_consecutive_failures")
            .and_then(Value::as_u64)
        {
            self.max_consecutive_failures = v.min(100) as u32;
        }
        if let Some(v) = fields.get("verify").and_then(Value::as_bool) {
            self.verify = v;
        }
        if let Some(items) = fields.get("allowed_tools").and_then(Value::as_array) {
            self.allowed_tools = items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(ToOwned::to_owned)
                .collect();
        }
    }
}

/// 任务累计用量。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct TaskUsage {
    pub steps: u32,
    pub tool_calls: u32,
    pub verification_calls: u32,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    pub elapsed_ms: u64,
    pub consecutive_failures: u32,
}

impl TaskUsage {
    /// 合并一次模型调用的 usage。
    pub fn add_usage(&mut self, usage: &Value) {
        let (prompt, completion, total) = usage_tokens(usage);
        self.prompt_tokens = self.prompt_tokens.saturating_add(prompt);
        self.completion_tokens = self.completion_tokens.saturating_add(completion);
        self.total_tokens = self.total_tokens.saturating_add(total);
    }
}

/// 一个持久任务。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Task {
    pub id: String,
    #[serde(default)]
    pub session_id: String,
    pub chat_id: i64,
    #[serde(default)]
    pub topic_id: Option<i32>,
    #[serde(default)]
    pub origin_message_id: Option<i64>,
    pub goal: String,
    #[serde(default)]
    pub acceptance: String,
    #[serde(default)]
    pub status: TaskStatus,
    #[serde(default)]
    pub plan: Vec<PlanStep>,
    #[serde(default)]
    pub current_step: usize,
    #[serde(default)]
    pub progress: String,
    #[serde(default)]
    pub result: String,
    #[serde(default)]
    pub evidence: Vec<String>,
    /// 运行时给模型的反馈（完成被拒、校验缺失项、预算提醒等）。
    #[serde(default)]
    pub feedback: String,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub created_at: u64,
    #[serde(default)]
    pub updated_at: u64,
    #[serde(default)]
    pub started_at: u64,
    #[serde(default)]
    pub finished_at: u64,
    #[serde(default)]
    pub trace_seq: u64,
    #[serde(default)]
    pub budget: TaskBudget,
    #[serde(default)]
    pub usage: TaskUsage,
    /// 预留：调用方附加的元信息（模型 / 来源命令等）。
    #[serde(default)]
    pub meta: Value,
}

impl Task {
    /// 开始一个新任务。
    pub fn new(seed: NewTask) -> Self {
        let now = unix_millis();
        let goal = seed.goal.trim().to_owned();
        let acceptance = seed.acceptance.trim().to_owned();
        let title: String = goal.chars().take(80).collect();
        Self {
            id: next_task_id(),
            session_id: seed.session_id,
            chat_id: seed.chat_id,
            topic_id: seed.topic_id,
            origin_message_id: seed.origin_message_id,
            goal,
            acceptance,
            status: TaskStatus::Pending,
            plan: if title.is_empty() {
                Vec::new()
            } else {
                vec![PlanStep::new(title)]
            },
            current_step: 0,
            progress: String::new(),
            result: String::new(),
            evidence: Vec::new(),
            feedback: String::new(),
            error: None,
            created_at: now,
            updated_at: now,
            started_at: 0,
            finished_at: 0,
            trace_seq: 0,
            budget: seed.budget,
            usage: TaskUsage::default(),
            meta: seed.meta.unwrap_or(Value::Null),
        }
    }

    /// 列表摘要。
    pub fn summary(&self) -> TaskSummary {
        TaskSummary {
            id: self.id.clone(),
            chat_id: self.chat_id,
            topic_id: self.topic_id,
            goal: self.goal.clone(),
            status: self.status,
            steps: self.usage.steps,
            tool_calls: self.usage.tool_calls,
            total_tokens: self.usage.total_tokens,
            updated_at: self.updated_at,
        }
    }

    /// 剩余步数；0 = 不设限。
    pub fn steps_left(&self) -> Option<u32> {
        (self.budget.max_steps > 0).then(|| self.budget.max_steps.saturating_sub(self.usage.steps))
    }

    /// 剩余工具调用数；0 = 不设限。
    pub fn tool_calls_left(&self) -> Option<u32> {
        (self.budget.max_tool_calls > 0).then(|| {
            self.budget
                .max_tool_calls
                .saturating_sub(self.usage.tool_calls)
        })
    }

    /// 渲染给模型看的状态块。
    pub fn state_text(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("任务 id：{}\n", self.id));
        out.push_str(&format!("状态：{}\n", self.status.as_str()));
        out.push_str(&format!("目标：{}\n", clip(&self.goal, 2_000)));
        if !self.acceptance.trim().is_empty() {
            out.push_str(&format!("验收条件：{}\n", clip(&self.acceptance, 2_000)));
        }
        if !self.progress.trim().is_empty() {
            out.push_str(&format!("当前进度：{}\n", clip(&self.progress, 2_000)));
        }
        if !self.plan.is_empty() {
            out.push_str("计划：\n");
            for (index, step) in self.plan.iter().enumerate() {
                out.push_str(&format!(
                    "{}. [{}] {}",
                    index + 1,
                    step.status.as_str(),
                    clip(&step.title, 300)
                ));
                if !step.detail.trim().is_empty() {
                    out.push_str(&format!(" — {}", clip(&step.detail, 500)));
                }
                out.push('\n');
            }
        }
        if !self.evidence.is_empty() {
            out.push_str("已有证据：\n");
            for item in self.evidence.iter().take(12) {
                out.push_str(&format!("- {}\n", clip(item, 500)));
            }
        }
        if !self.feedback.trim().is_empty() {
            out.push_str(&format!(
                "运行时反馈（必须处理）：{}\n",
                clip(&self.feedback, 1_500)
            ));
        }
        if !self.result.trim().is_empty() && self.status != TaskStatus::Completed {
            out.push_str(&format!(
                "上一次提交的最终结果（可能未通过校验）：{}\n",
                clip(&self.result, 2_000)
            ));
        }
        out.push_str(&format!(
            "预算：步数 {}/{}，工具 {}/{}，token {}/{}，墙钟 {}s/{}\n",
            self.usage.steps,
            budget_label(u64::from(self.budget.max_steps)),
            self.usage.tool_calls,
            budget_label(u64::from(self.budget.max_tool_calls)),
            self.usage.total_tokens,
            budget_label(self.budget.max_tokens),
            self.usage.elapsed_ms / 1_000,
            budget_label(self.budget.max_seconds),
        ));
        out
    }
}

/// 新建任务入参。
#[derive(Debug, Clone)]
pub struct NewTask {
    pub chat_id: i64,
    pub topic_id: Option<i32>,
    pub session_id: String,
    pub origin_message_id: Option<i64>,
    pub goal: String,
    pub acceptance: String,
    pub budget: TaskBudget,
    pub meta: Option<Value>,
}

/// 启动 / 恢复一次任务执行的入参。
#[derive(Debug, Clone)]
pub struct TaskRequest {
    pub key: ChatKey,
    pub session_id: Option<String>,
    pub goal: String,
    pub acceptance: String,
    pub origin_message_id: Option<i64>,
    pub system_prompt: Option<String>,
    pub model: Option<String>,
    pub max_tokens: Option<u32>,
    pub budget: TaskBudget,
    /// 指定已有任务 id 时从它的状态继续，而不是新建。
    pub resume: Option<String>,
    /// 恢复 `waiting_user` 任务时用户补充的回答。
    pub user_input: Option<String>,
}

/// 列表摘要。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TaskSummary {
    pub id: String,
    pub chat_id: i64,
    pub topic_id: Option<i32>,
    pub goal: String,
    pub status: TaskStatus,
    pub steps: u32,
    pub tool_calls: u32,
    pub total_tokens: u64,
    pub updated_at: u64,
}

/// 轨迹事件类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TraceKind {
    Started,
    User,
    Step,
    Assistant,
    ToolCall,
    ToolResult,
    ToolError,
    Decision,
    Verification,
    Completed,
    Failed,
    Cancelled,
    Note,
}

/// 一条追加轨迹。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TraceEvent {
    pub seq: u64,
    pub at: u64,
    pub kind: TraceKind,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub data: Value,
}

/// 控制工具里的决定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecisionStatus {
    Continue,
    Done,
    NeedUser,
    Failed,
}

impl DecisionStatus {
    /// 稳定字符串。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Continue => "continue",
            Self::Done => "done",
            Self::NeedUser => "need_user",
            Self::Failed => "failed",
        }
    }
}

/// 模型通过控制工具提交的一次任务决定。
#[derive(Debug, Clone, PartialEq)]
pub struct TaskDecision {
    pub status: DecisionStatus,
    pub progress: String,
    pub plan: Option<Vec<PlanStep>>,
    pub current_step: Option<usize>,
    pub reply: Option<String>,
    pub evidence: Vec<String>,
    pub reason: Option<String>,
}

impl TaskDecision {
    /// 回填给模型的确认文本。
    pub fn ack(&self) -> String {
        json!({
            "ok": true,
            "accepted": true,
            "status": self.status.as_str(),
            "note": match self.status {
                DecisionStatus::Done => "已提交，运行时将校验结果与证据",
                DecisionStatus::Continue => "已记录，继续执行",
                DecisionStatus::NeedUser => "已暂停，等待用户回答",
                DecisionStatus::Failed => "已终止任务",
            }
        })
        .to_string()
    }
}

/// 独立校验器的结论。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionVerdict {
    pub complete: bool,
    pub missing: Vec<String>,
    pub reason: String,
}

/// 任务执行结果。
#[derive(Debug, Clone)]
pub struct TaskOutcome {
    pub task: Task,
    pub reply: String,
    pub stop_reason: Option<String>,
}

/// 任务库：文件是唯一真相源，进程内用一把锁把所有读改写串起来。
pub struct TaskStore {
    dir: PathBuf,
    lock: Mutex<()>,
}

impl TaskStore {
    /// 打开任务目录。
    pub fn open(config: &Config) -> AgentResult<Self> {
        let dir = config.task_path();
        fs::create_dir_all(&dir).map_err(|error| {
            AgentError::Store(format!("建目录 {} 失败：{error}", dir.display()))
        })?;
        Ok(Self {
            dir,
            lock: Mutex::new(()),
        })
    }

    /// 目录。
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// 新建任务并落盘。
    pub fn create(&self, seed: NewTask) -> AgentResult<Task> {
        let task = Task::new(seed);
        let _guard = self.lock();
        fs::create_dir_all(self.path_of(&task.id).parent().unwrap_or(&self.dir))
            .map_err(|error| AgentError::Store(format!("建任务目录失败：{error}")))?;
        self.save_unlocked(&task)?;
        Ok(task)
    }

    /// 读任务。
    pub fn load(&self, id: &str) -> AgentResult<Option<Task>> {
        let _guard = self.lock();
        self.load_unlocked(id)
    }

    /// 在锁内读改写；取消和运行器不会互相覆盖终态。
    pub fn update(&self, id: &str, edit: impl FnOnce(&mut Task)) -> AgentResult<Task> {
        let _guard = self.lock();
        let Some(mut task) = self.load_unlocked(id)? else {
            return Err(AgentError::BadRequest(format!("任务 {id} 不存在")));
        };
        edit(&mut task);
        task.updated_at = unix_millis();
        self.save_unlocked(&task)?;
        Ok(task)
    }

    /// 取消任务；已经终态时保持原状。
    pub fn cancel(&self, id: &str, reason: &str) -> AgentResult<Task> {
        self.update(id, |task| {
            if !task.status.is_terminal() {
                task.status = TaskStatus::Cancelled;
                task.error = Some(reason.to_owned());
                task.finished_at = unix_millis();
            }
        })
    }

    /// 列出任务；`chat_id` 为空时列全部。最多返回最近 `limit` 个。
    pub fn list(&self, chat_id: Option<i64>, limit: usize) -> AgentResult<Vec<TaskSummary>> {
        let _guard = self.lock();
        let mut tasks = self.list_unlocked()?;
        if let Some(chat_id) = chat_id {
            tasks.retain(|task| task.chat_id == chat_id);
        }
        tasks.sort_by(|left, right| {
            right
                .updated_at
                .cmp(&left.updated_at)
                .then_with(|| left.id.cmp(&right.id))
        });
        Ok(tasks
            .into_iter()
            .take(limit.max(1))
            .map(|task| task.summary())
            .collect())
    }

    /// 某个 chat / topic 里最近一个未结束任务。
    pub fn active_for(&self, chat_id: i64, topic_id: Option<i32>) -> AgentResult<Option<Task>> {
        let _guard = self.lock();
        let mut tasks = self
            .list_unlocked()?
            .into_iter()
            .filter(|task| {
                task.chat_id == chat_id && task.topic_id == topic_id && !task.status.is_terminal()
            })
            .collect::<Vec<_>>();
        tasks.sort_by(|left, right| right.updated_at.cmp(&left.updated_at));
        Ok(tasks.into_iter().next())
    }

    /// 任务总数。
    pub fn count(&self) -> AgentResult<usize> {
        let _guard = self.lock();
        Ok(self.list_unlocked()?.len())
    }

    /// 追加一条轨迹；返回事件序号。
    pub fn append_trace(
        &self,
        id: &str,
        kind: TraceKind,
        message: &str,
        data: Value,
    ) -> AgentResult<u64> {
        let _guard = self.lock();
        let Some(mut task) = self.load_unlocked(id)? else {
            return Err(AgentError::BadRequest(format!("任务 {id} 不存在")));
        };
        task.trace_seq = task.trace_seq.saturating_add(1);
        task.updated_at = unix_millis();
        let event = TraceEvent {
            seq: task.trace_seq,
            at: task.updated_at,
            kind,
            message: clip(message, TRACE_TEXT_MAX_CHARS),
            data: clip_json(data, TRACE_TEXT_MAX_CHARS),
        };
        self.save_unlocked(&task)?;
        self.append_trace_line(&task.id, &event)?;
        Ok(event.seq)
    }

    /// 读最近 N 条轨迹；坏行只跳过。
    pub fn trace_tail(&self, id: &str, limit: usize) -> AgentResult<Vec<TraceEvent>> {
        let _guard = self.lock();
        let path = self.trace_path(id)?;
        let Ok(text) = fs::read_to_string(&path) else {
            return Ok(Vec::new());
        };
        let mut events = text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .filter_map(|line| serde_json::from_str::<TraceEvent>(line).ok())
            .collect::<Vec<_>>();
        if events.len() > limit.max(1) {
            events.drain(..events.len() - limit.max(1));
        }
        Ok(events)
    }

    /// 清理终态且过期的任务（按 TTL 天）；返回删除数。
    pub fn prune(&self, ttl_days: u64) -> AgentResult<usize> {
        if ttl_days == 0 {
            return Ok(0);
        }
        let _guard = self.lock();
        let now = unix_millis();
        let ttl_ms = ttl_days.saturating_mul(86_400_000);
        let mut removed = 0usize;
        for task in self.list_unlocked()? {
            if task.status.is_terminal() && now.saturating_sub(task.updated_at) > ttl_ms {
                let dir = self.task_dir(&task.id)?;
                if fs::remove_dir_all(&dir).is_ok() {
                    removed += 1;
                }
            }
        }
        Ok(removed)
    }

    // ── 内部 ────────────────────────────────────────────────────────

    fn lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn load_unlocked(&self, id: &str) -> AgentResult<Option<Task>> {
        let path = self.path_of(id);
        match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice::<Task>(&bytes)
                .map(Some)
                .map_err(|error| {
                    AgentError::Store(format!("解析 {} 失败：{error}", path.display()))
                }),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(AgentError::Store(format!(
                "读 {} 失败：{error}",
                path.display()
            ))),
        }
    }

    fn save_unlocked(&self, task: &Task) -> AgentResult<()> {
        let bytes = serde_json::to_vec_pretty(task)
            .map_err(|error| AgentError::Store(format!("序列化任务 {} 失败：{error}", task.id)))?;
        crate::session::atomic_write(&self.path_of(&task.id), &bytes)
    }

    fn list_unlocked(&self) -> AgentResult<Vec<Task>> {
        let entries = fs::read_dir(&self.dir).map_err(|error| {
            AgentError::Store(format!("读目录 {} 失败：{error}", self.dir.display()))
        })?;
        let mut tasks = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path().join("task.json");
            if let Ok(bytes) = fs::read(path)
                && let Ok(task) = serde_json::from_slice::<Task>(&bytes)
            {
                tasks.push(task);
            }
        }
        Ok(tasks)
    }

    fn append_trace_line(&self, id: &str, event: &TraceEvent) -> AgentResult<()> {
        let path = self.trace_path(id)?;
        let line = serde_json::to_string(event)
            .map_err(|error| AgentError::Store(format!("序列化轨迹失败：{error}")))?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|error| AgentError::Store(format!("打开 {} 失败：{error}", path.display())))?;
        file.write_all(line.as_bytes())
            .and_then(|_| file.write_all(b"\n"))
            .map_err(|error| AgentError::Store(format!("写 {} 失败：{error}", path.display())))?;
        self.trim_trace(id, &path)
    }

    fn trim_trace(&self, id: &str, path: &Path) -> AgentResult<()> {
        let Ok(text) = fs::read_to_string(path) else {
            return Ok(());
        };
        let lines = text.lines().count();
        if lines <= TRACE_MAX_EVENTS {
            return Ok(());
        }
        let drop = lines - TRACE_MAX_EVENTS;
        let kept = text.lines().skip(drop).collect::<Vec<_>>().join("\n");
        crate::session::atomic_write(path, kept.as_bytes())
            .map_err(|error| AgentError::Store(format!("裁剪任务 {id} 轨迹失败：{error}")))
    }

    fn path_of(&self, id: &str) -> PathBuf {
        self.task_dir(id)
            .unwrap_or_else(|_| self.dir.join("invalid"))
            .join("task.json")
    }

    fn task_dir(&self, id: &str) -> AgentResult<PathBuf> {
        if id.is_empty()
            || id.contains('/')
            || id.contains('\\')
            || id.contains("..")
            || id.contains('\0')
        {
            return Err(AgentError::BadRequest(format!("非法任务 id：{id}")));
        }
        Ok(self.dir.join(id))
    }

    fn trace_path(&self, id: &str) -> AgentResult<PathBuf> {
        self.task_dir(id).map(|dir| dir.join("trace.jsonl"))
    }
}

/// 取 usage 里的 token 数；三种协议字段不同，统一成 (prompt, completion, total)。
pub fn usage_tokens(usage: &Value) -> (u64, u64, u64) {
    let number = |key: &str| usage.get(key).and_then(Value::as_u64).unwrap_or(0);
    let prompt = number("prompt_tokens").max(number("input_tokens"));
    let completion = number("completion_tokens").max(number("output_tokens"));
    let total = usage
        .get("total_tokens")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| prompt.saturating_add(completion));
    (prompt, completion, total)
}

/// 解析模型通过控制工具提交的 JSON。
pub fn parse_decision(value: &Value) -> Result<TaskDecision, String> {
    let status_text = value
        .get("status")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| "control 缺少 status（continue / done / need_user / failed）".to_owned())?;
    let status = match status_text.to_ascii_lowercase().as_str() {
        "continue" | "progress" | "working" => DecisionStatus::Continue,
        "done" | "complete" | "completed" | "finished" => DecisionStatus::Done,
        "need_user" | "need-user" | "wait" | "waiting_user" | "ask" => DecisionStatus::NeedUser,
        "failed" | "fail" | "blocked" | "error" => DecisionStatus::Failed,
        other => {
            return Err(format!(
                "未知 status：{other}（只认 continue / done / need_user / failed）"
            ));
        }
    };
    let progress = value
        .get("progress")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let reply = value
        .get("reply")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(ToOwned::to_owned);
    let reason = value
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(ToOwned::to_owned);
    let plan = value.get("plan").and_then(parse_plan);
    let current_step = value
        .get("current_step")
        .and_then(Value::as_u64)
        .map(|step| step.max(1) as usize);
    let evidence = parse_string_list(value.get("evidence"));

    if status == DecisionStatus::Done && reply.is_none() {
        return Err("status=done 时必须给 reply（最终给用户的答复）".to_owned());
    }
    if status == DecisionStatus::NeedUser && reply.is_none() {
        return Err("status=need_user 时必须给 reply（要问用户的问题）".to_owned());
    }
    if status == DecisionStatus::Failed && reason.is_none() {
        return Err("status=failed 时必须给 reason".to_owned());
    }

    Ok(TaskDecision {
        status,
        progress,
        plan,
        current_step,
        reply,
        evidence,
        reason,
    })
}

/// 控制工具 schema。
pub fn control_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "status": {
                "type": "string",
                "enum": ["continue", "done", "need_user", "failed"]
            },
            "progress": {
                "type": "string",
                "description": "一句话更新当前进度；continue 时必填"
            },
            "plan": {
                "type": "array",
                "description": "可选：用新计划整体替换旧计划",
                "items": {
                    "type": "object",
                    "properties": {
                        "title": { "type": "string" },
                        "status": {
                            "type": "string",
                            "enum": ["pending", "in_progress", "done", "failed", "skipped"]
                        },
                        "detail": { "type": "string" }
                    },
                    "required": ["title"]
                }
            },
            "current_step": {
                "type": "integer",
                "description": "当前正在执行的计划步骤序号（1 起）"
            },
            "reply": {
                "type": "string",
                "description": "done = 最终答复；need_user = 要问用户的问题"
            },
            "evidence": {
                "type": "array",
                "items": { "type": "string" },
                "description": "支持完成结论的观测 / 工具结果 / 产物引用"
            },
            "reason": {
                "type": "string",
                "description": "failed 时的原因"
            }
        },
        "required": ["status"],
        "additionalProperties": false
    })
}

/// 按协议渲染控制工具定义。
pub fn control_definition(protocol: ProtocolKind) -> Value {
    match protocol {
        ProtocolKind::OpenAiChat => json!({
            "type": "function",
            "function": {
                "name": CONTROL_TOOL,
                "description": CONTROL_DESCRIPTION,
                "parameters": control_schema(),
            }
        }),
        ProtocolKind::OpenAiResponses => json!({
            "type": "function",
            "name": CONTROL_TOOL,
            "description": CONTROL_DESCRIPTION,
            "parameters": control_schema(),
        }),
        ProtocolKind::AnthropicMessages => json!({
            "name": CONTROL_TOOL,
            "description": CONTROL_DESCRIPTION,
            "input_schema": control_schema(),
        }),
    }
}

/// 把控制工具追加到已有定义；没有工具时也能得到只含控制工具的数组。
pub fn append_control_definition(protocol: ProtocolKind, definitions: Option<Value>) -> Value {
    let mut tools = match definitions {
        Some(Value::Array(items)) => items,
        Some(other) => vec![other],
        None => Vec::new(),
    };
    tools.push(control_definition(protocol));
    Value::Array(tools)
}

/// 解析独立校验器的 JSON 结论。
pub fn parse_verdict(content: &str) -> Result<CompletionVerdict, String> {
    let Some(object) = extract_json_object(content) else {
        return Err("校验器没有返回 JSON 对象".to_owned());
    };
    let complete = object
        .get("complete")
        .and_then(Value::as_bool)
        .or_else(|| {
            object
                .get("verdict")
                .and_then(Value::as_str)
                .map(|text| text.trim().eq_ignore_ascii_case("complete"))
        })
        .ok_or_else(|| "校验器缺少 complete / verdict".to_owned())?;
    Ok(CompletionVerdict {
        complete,
        missing: parse_string_list(object.get("missing")),
        reason: object
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned(),
    })
}

/// 从一段文本里找第一个 `{...}`；容忍模型包了代码围栏。
pub fn extract_json_object(content: &str) -> Option<Value> {
    let start = content.find('{')?;
    let end = content.rfind('}')?;
    if end < start {
        return None;
    }
    serde_json::from_str::<Value>(&content[start..=end]).ok()
}

/// 把轨迹渲染成给模型看的有界摘要。
pub fn render_trace(events: &[TraceEvent], max_chars: usize) -> String {
    let mut out = String::new();
    for event in events {
        let mut line = format!(
            "[{}] {}: {}",
            event.seq,
            event.kind_label(),
            clip(&event.message, 500)
        );
        let data = match &event.data {
            Value::Null => String::new(),
            Value::String(text) => clip(text, 500),
            other => clip(&other.to_string(), 500),
        };
        if !data.is_empty() {
            line.push_str(" | ");
            line.push_str(&data);
        }
        if out.chars().count() + line.chars().count() > max_chars {
            break;
        }
        out.push_str(&line);
        out.push('\n');
    }
    out.trim_end().to_owned()
}

impl TraceEvent {
    fn kind_label(&self) -> &'static str {
        match self.kind {
            TraceKind::Started => "started",
            TraceKind::User => "user",
            TraceKind::Step => "step",
            TraceKind::Assistant => "assistant",
            TraceKind::ToolCall => "tool_call",
            TraceKind::ToolResult => "tool_result",
            TraceKind::ToolError => "tool_error",
            TraceKind::Decision => "decision",
            TraceKind::Verification => "verification",
            TraceKind::Completed => "completed",
            TraceKind::Failed => "failed",
            TraceKind::Cancelled => "cancelled",
            TraceKind::Note => "note",
        }
    }
}

fn parse_plan(value: &Value) -> Option<Vec<PlanStep>> {
    let items = value.as_array()?;
    let mut plan = Vec::with_capacity(items.len());
    for item in items {
        match item {
            Value::String(title) if !title.trim().is_empty() => {
                plan.push(PlanStep::new(title.trim()));
            }
            Value::Object(fields) => {
                let title = fields
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|title| !title.is_empty())?;
                let status = fields
                    .get("status")
                    .and_then(Value::as_str)
                    .map(parse_step_status)
                    .unwrap_or_default();
                plan.push(PlanStep {
                    title: title.to_owned(),
                    status,
                    detail: fields
                        .get("detail")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_owned(),
                    evidence: parse_string_list(fields.get("evidence")),
                });
            }
            _ => {}
        }
    }
    (!plan.is_empty()).then_some(plan)
}

fn parse_step_status(text: &str) -> StepStatus {
    match text.trim().to_ascii_lowercase().as_str() {
        "in_progress" | "in-progress" | "doing" | "current" => StepStatus::InProgress,
        "done" | "complete" | "completed" => StepStatus::Done,
        "failed" | "error" => StepStatus::Failed,
        "skipped" | "skip" => StepStatus::Skipped,
        _ => StepStatus::Pending,
    }
}

fn parse_string_list(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(ToOwned::to_owned)
            .collect(),
        Some(Value::String(text)) if !text.trim().is_empty() => vec![text.trim().to_owned()],
        _ => Vec::new(),
    }
}

fn clip(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let out: String = chars.by_ref().take(max_chars.max(1)).collect();
    if chars.next().is_some() {
        format!("{out}…")
    } else {
        out
    }
}

fn clip_json(value: Value, max_chars: usize) -> Value {
    match value {
        Value::Null => Value::Null,
        Value::String(text) => Value::String(clip(&text, max_chars)),
        other => {
            let text = other.to_string();
            let clipped = clip(&text, max_chars);
            serde_json::from_str(&clipped).unwrap_or(Value::String(clipped))
        }
    }
}

fn budget_label(limit: u64) -> String {
    if limit == 0 {
        "不限".to_owned()
    } else {
        limit.to_string()
    }
}

fn next_task_id() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis())
        .unwrap_or(0);
    let seq = TASK_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("t{millis}-{}-{seq}", std::process::id())
}

fn unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

/// 兼容旧工具：读文件时跳过 BOM / 空行。
#[allow(dead_code)]
fn read_file_lossy(path: &Path) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|text| text.trim_start_matches('\u{feff}').to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_control_decision() {
        let value = json!({
            "status": "done",
            "progress": "已发送并核对消息 id",
            "reply": "完成",
            "evidence": ["send 返回 message_id=42"]
        });
        let decision = parse_decision(&value).unwrap();
        assert_eq!(decision.status, DecisionStatus::Done);
        assert_eq!(decision.reply.as_deref(), Some("完成"));
        assert_eq!(decision.evidence.len(), 1);
    }

    #[test]
    fn done_without_reply_is_rejected() {
        let value = json!({ "status": "done", "progress": "完成" });
        assert!(parse_decision(&value).is_err());
    }

    #[test]
    fn parses_verdict() {
        let verdict = parse_verdict(
            r#"```json
{"complete": false, "missing": ["没有实际发送证据"], "reason": "只调用了草稿"}
```"#,
        )
        .unwrap();
        assert!(!verdict.complete);
        assert_eq!(verdict.missing.len(), 1);
    }

    #[test]
    fn usage_tokens_handles_anthropic_shape() {
        let usage = json!({ "input_tokens": 12, "output_tokens": 8 });
        assert_eq!(usage_tokens(&usage), (12, 8, 20));
    }

    #[test]
    fn task_store_roundtrips_and_traces() {
        let dir = std::env::current_dir().unwrap().join(".tmp").join(format!(
            "fuyubot-agent-task-test-{}-{}",
            std::process::id(),
            unix_millis()
        ));
        let mut config = Config::default();
        config.task_dir = dir.display().to_string();
        let store = TaskStore::open(&config).unwrap();
        let task = store
            .create(NewTask {
                chat_id: 42,
                topic_id: Some(7),
                session_id: "42__7".to_owned(),
                origin_message_id: Some(100),
                goal: "查资料并发送结果".to_owned(),
                acceptance: "消息真的发出去".to_owned(),
                budget: TaskBudget::default(),
                meta: None,
            })
            .unwrap();
        assert_eq!(store.load(&task.id).unwrap().unwrap().goal, task.goal);
        store
            .update(&task.id, |task| {
                task.status = TaskStatus::Running;
                task.progress = "开始".to_owned();
            })
            .unwrap();
        store
            .append_trace(&task.id, TraceKind::Step, "第 1 步", json!({}))
            .unwrap();
        store
            .append_trace(&task.id, TraceKind::Decision, "continue", json!({}))
            .unwrap();
        let trace = store.trace_tail(&task.id, 10).unwrap();
        assert_eq!(trace.len(), 2);
        store.cancel(&task.id, "test").unwrap();
        let task = store.load(&task.id).unwrap().unwrap();
        assert_eq!(task.status, TaskStatus::Cancelled);
        assert!(store.active_for(42, Some(7)).unwrap().is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn budget_merge_clamps_values() {
        let mut budget = TaskBudget::default();
        budget.merge_json(Some(&json!({
            "max_steps": 0,
            "max_tool_calls": 999999,
            "verify": false,
            "allowed_tools": ["fengyegf.agent.*"]
        })));
        assert_eq!(budget.max_steps, 0);
        assert_eq!(budget.max_tool_calls, 10_000);
        assert!(!budget.verify);
        assert_eq!(budget.allowed_tools, vec!["fengyegf.agent.*"]);
    }
}
