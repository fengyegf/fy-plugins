//! 一轮推理的编排：会话历史 → 提示词 → 网关 → 落历史 / 循环迭代。
//!
//! 这里是唯一"组合"的地方：网关不管历史，会话库不管提示词。两个取舍值得记下来：
//!
//! 1. **失败不落历史**：网关报错（没装、没 key、上游 4xx）时整轮丢弃，user 消息也
//!    不留。否则下一次请求会看到一条"用户说了但没人回答"的孤立消息，模型容易把那句
//!    当成还没处理完的指令重复回答。
//! 2. **工具调用是一个内循环**：模型点了工具就同步执行（宿主 `call_tool_result`），
//!    把结果回填上下文再问一次。这里不设固定轮数：模型可以一直调用，直到自己给出
//!    文本；只有 `loopwatch` 发现同一个工具持续返回同一个结果时才停止下发工具，
//!    并让模型基于已有信息收口。
//! 3. **循环模式靠文本 / 停滞收敛**：每轮追加一条"继续推进 / 完成就回 DONE"的指令；
//!    模型以 DONE 结尾即停；没有显式 `max_turns` 时也不封顶，模型连续复读同一段
//!    文本时由 `loopwatch` 自动收口。调用方显式传 `max_turns` 时仍尊重这个上限。
//! 4. **历史默认全量带**：会话里的消息全部进上下文；太长时用 `compress` 把历史压成
//!    一份摘要（摘要以 system 消息注入），而不是在每轮悄悄裁掉最近 N 条。
//!
//! 网关调用是同步阻塞的，只能在 worker 线程 / 工具处理器里跑。

use std::sync::Arc;
use std::time::{Duration, Instant};

use fuyubot_plugin_api::{HostApi, HostExt};
use serde_json::{Value, json};

use crate::core::{
    AgentError, AgentResult, ChatKey, ChatMessage, Config, RunMode, TurnOutcome, TurnRequest,
    consts,
};
use crate::session::{Session, SessionStore};

use super::completion::ProtocolKind;
use super::loopwatch::{TextLoopMonitor, ToolLoopMonitor};
use super::models::ModelBudget;
use super::registry::Registry;
use super::task::{
    CONTROL_TOOL, DecisionStatus, NewTask, StepStatus, Task, TaskDecision, TaskOutcome,
    TaskRequest, TaskStatus, TaskStore, TraceKind, append_control_definition, parse_decision,
    parse_verdict, render_trace, usage_tokens,
};
use super::toolcall::{assistant_entries, result_entries};
use super::tools::ToolCatalog;
use super::{ArtifactStore, Completion, GatewayClient, PromptBuilder, compact};

/// 循环模式每轮追加的推进指令。
const LOOP_NUDGE: &str = "继续推进；如果任务已完成，只回复 DONE。";
/// 循环收敛标记。
const DONE_MARKER: &str = "DONE";
/// 会话标题取首条用户消息的前 N 个字符。
const TITLE_CHARS: usize = 40;

/// 任务模式的执行协议：模型必须通过控制工具汇报，而不是自报完成。
const TASK_PROTOCOL: &str = r#"

## 持久任务协议（必须遵守）
你正在一个持久任务里执行，不是单次聊天。
1. 需要外部信息或副作用时调用工具；工具结果会原样回填给你。
2. 每轮结束前必须调用 `fengyegf.agent.control` 汇报：continue / done / need_user / failed。
3. `continue` 要写清 progress，并在 plan 里更新步骤状态；不要原地空转。
4. `done` 必须给最终 reply 和 evidence。只要本轮执行过工具，evidence 就必须包含可核对的观测（消息 id、文件路径、接口返回、测试结果等）。
5. `need_user` 只在确实缺少必要信息时使用，reply 要写成用户能直接回答的问题。
6. `failed` 必须给 reason；不要用自然语言假装完成。
7. 计划是活文档：发现路径不成立时用 plan 整体替换，并说明原因。
"#;

/// 独立校验器协议。
const VERIFY_PROTOCOL: &str = r#"你是任务完成校验器，不是执行者。
只判断给定任务是否真的完成，不继续执行、不调用工具。
检查：目标是否满足；验收条件是否满足；证据是否真实可核对；是否存在失败工具被忽略；
是否把草稿 / 计划 / 推测说成了已完成。
只输出一个 JSON 对象：
{"complete":true|false,"missing":["缺失项"],"reason":"一句话结论"}
不要输出 JSON 以外的内容。"#;

/// 一次任务步骤的中间结果。
struct StepRun {
    decision: TaskDecision,
    prompt_tokens: u64,
    completion_tokens: u64,
    total_tokens: u64,
    turns: u32,
    tool_errors: u32,
    model: Option<String>,
    text: String,
}

/// 一次完成校验的结果。
struct VerificationRun {
    verdict: super::task::CompletionVerdict,
    prompt_tokens: u64,
    completion_tokens: u64,
    total_tokens: u64,
    model: Option<String>,
}

/// Agent 运行时：把"一轮对话"翻译成网关请求并维护历史。
pub struct AgentEngine {
    host: HostApi,
    config: Arc<Config>,
    gateway: GatewayClient,
    /// 插件注册进来的能力（工具目录每轮读它）。
    registry: Arc<Registry>,
    /// 长工具结果缓存（工具目录写、读取工具读）。
    artifacts: Arc<ArtifactStore>,
    /// 持久任务库：任务模式的状态 / 计划 / 轨迹 / 恢复都靠它。
    tasks: Arc<TaskStore>,
}

/// 一次流式推理的结果。
#[derive(Debug, Clone)]
pub struct StreamOutcome {
    /// 已收到的文本（可能为空 / 部分）。
    pub reply: String,
    /// 会话 id。
    pub session: String,
    /// 是否被用户 / 网关取消。
    pub cancelled: bool,
    /// 中途错误（有文本时也返回，调用方决定照不照发）。
    pub error: Option<String>,
    pub model: Option<String>,
    pub usage: Value,
}

/// 一次 run 的中间结果。
struct TurnDraft {
    reply: String,
    turns: u32,
    /// 这一轮执行了几轮工具调用。
    tool_calls: u32,
    /// 监控判定停滞时的原因。
    stop_reason: Option<String>,
    usage: Value,
    model: Option<String>,
}

/// 一次历史压缩的结果。
#[derive(Debug, Clone)]
pub struct Compression {
    /// 会话 id。
    pub session: String,
    /// 压缩掉的消息条数。
    pub removed: usize,
    /// 生成的摘要。
    pub summary: String,
}

impl AgentEngine {
    /// 建引擎。
    pub fn new(
        host: HostApi,
        config: Arc<Config>,
        registry: Arc<Registry>,
        artifacts: Arc<ArtifactStore>,
        tasks: Arc<TaskStore>,
    ) -> Self {
        let gateway = GatewayClient::new(host, &config);
        Self {
            host,
            config,
            gateway,
            registry,
            artifacts,
            tasks,
        }
    }

    /// 注册表条目数（describe / 诊断用）。
    pub fn registry_count(&self) -> usize {
        self.registry.len()
    }

    /// 配置。
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// 网关。
    pub fn gateway(&self) -> &GatewayClient {
        &self.gateway
    }

    /// 宿主。
    pub fn host(&self) -> HostApi {
        self.host
    }

    /// 当前模型与预算（只读缓存，不发起网络请求；describe / status 用）。
    pub fn cached_model(&self) -> Option<super::models::ResolvedModel> {
        self.gateway.cached_model(None)
    }

    /// 重新下载 OpenRouter 模型表并落到本地缓存。
    pub fn refresh_model_table(&self) -> AgentResult<super::models::ModelUpdate> {
        self.gateway.refresh_model_table().map_err(AgentError::Host)
    }

    /// 现查宿主工具表；宿主没有工具时返回 `None`。
    ///
    /// 不缓存：宿主工具表随插件热插拔变化，缓存住名字会让模型拿着已卸载的工具
    /// 去调（宿主回 `NoHandler`）。
    fn tool_catalog(&self, budget: &ModelBudget) -> Option<ToolCatalog> {
        let catalog = ToolCatalog::load(
            &self.host,
            &self.config.tool_denylist,
            budget.tool_result_max_chars,
            budget.tool_result_page_chars,
            true,
            true,
            &self.registry,
            Arc::clone(&self.artifacts),
        );
        (!catalog.is_empty()).then_some(catalog)
    }

    /// 这一轮会不会给模型下发工具（worker 用它决定能不能走网关真流式）。
    pub fn tools_active(&self) -> bool {
        self.tool_catalog(&ModelBudget::default()).is_some()
    }

    /// 本次下发的工具数（describe / 诊断用）。
    pub fn tool_count(&self) -> usize {
        self.tool_catalog(&ModelBudget::default())
            .map(|catalog| catalog.len())
            .unwrap_or(0)
    }

    /// 本次下发的工具名（describe / 诊断用）。
    pub fn tool_names(&self) -> Vec<String> {
        self.tool_catalog(&ModelBudget::default())
            .map(|catalog| catalog.names().map(str::to_owned).collect())
            .unwrap_or_default()
    }

    /// 本次走插件共享服务的能力数（describe / 诊断用）。
    pub fn service_tool_count(&self) -> usize {
        self.tool_catalog(&ModelBudget::default())
            .map(|catalog| catalog.service_count())
            .unwrap_or(0)
    }

    /// 系统提示：自定义优先；始终附加富消息语法说明。
    fn prompt_builder(&self, custom: Option<&str>) -> PromptBuilder {
        match custom.map(str::trim).filter(|prompt| !prompt.is_empty()) {
            Some(prompt) => PromptBuilder {
                system: super::prompt::with_guide(prompt),
            },
            None => PromptBuilder::from_config(&self.config),
        }
    }

    /// 跑一轮（single 一次调用；loop 多轮迭代）。
    ///
    /// 成功后才落历史（见模块注释第 1 条）；会话标题取首条用户消息前 40 个字符。
    pub fn run(
        &self,
        store: &SessionStore,
        request: &TurnRequest,
        mode: RunMode,
        max_turns: Option<u32>,
    ) -> AgentResult<TurnOutcome> {
        let user_text = request.user_text.trim();
        if user_text.is_empty() {
            return Err(AgentError::BadRequest("用户消息为空".to_owned()));
        }

        // 指定了会话 id 就用它（不存在算参数错误），否则按 chat + topic 归。
        let key = resolve_key(store, request)?;
        let session = match store.load(&key)? {
            Some(session) => session,
            None => store.ensure(&key, &session_title(user_text))?,
        };

        let builder = self.prompt_builder(request.system_prompt.as_deref());
        let messages = builder.messages(&session.messages, &session.summary, user_text);
        let resolved_model = self.gateway.resolve_model(request.model.as_deref());
        let model = resolved_model.requested_id();
        let max_tokens = request
            .max_tokens
            .or(resolved_model.budget.response_max_tokens);
        // 采样温度不固定：交给网关默认值，Agent 不替用户「调手感」。
        let temperature = None;
        let catalog = self.tool_catalog(&resolved_model.budget);

        let draft = match mode {
            RunMode::Single => {
                let mut tool_loop = ToolLoopMonitor::default();
                let (completion, tool_calls, stop_reason) = self.complete_with_tools(
                    catalog.as_ref(),
                    messages,
                    model,
                    max_tokens,
                    temperature,
                    &mut tool_loop,
                )?;
                let reply = completion.content.trim().to_owned();
                if reply.is_empty() {
                    return Err(empty_completion(&completion));
                }
                TurnDraft {
                    reply,
                    turns: 1,
                    tool_calls,
                    stop_reason,
                    usage: completion.usage,
                    model: completion.model,
                }
            }
            RunMode::Agent => {
                return Err(AgentError::BadRequest(
                    "任务模式请走 run_task（需要持久任务库）".to_owned(),
                ));
            }
            RunMode::Loop => self.run_loop(
                messages,
                model,
                max_tokens,
                temperature,
                max_turns,
                catalog.as_ref(),
            )?,
        };

        // 只有成功才落历史：失败的轮次整轮丢弃（见模块注释第 1 条）。
        let now = crate::unix_now();
        store.append(
            &key,
            &[
                ChatMessage::user(user_text, now),
                ChatMessage::assistant(draft.reply.as_str(), now),
            ],
        )?;

        Ok(TurnOutcome {
            reply: draft.reply,
            session: session.id,
            model: draft
                .model
                .or_else(|| resolved_model.requested_id().map(ToOwned::to_owned))
                .or_else(|| configured_model(model, &self.config)),
            turns: draft.turns,
            tool_calls: draft.tool_calls,
            stop_reason: draft.stop_reason,
            usage: draft.usage,
        })
    }

    /// 任务库（命令 / API / 诊断共用）。
    pub fn tasks(&self) -> Arc<TaskStore> {
        Arc::clone(&self.tasks)
    }

    /// 跑一个真正的任务：持久状态 + 计划 + 工具轨迹 + 完成校验。
    ///
    /// 和 [`Self::run`] 的区别：这里的最小单位是“任务”而不是“一条消息”。
    /// 每步都从落盘状态重建上下文；模型只能通过控制工具推进或收口；
    /// 完成结论要经过运行时证据检查与可选的独立校验。
    pub fn run_task(&self, store: &SessionStore, request: TaskRequest) -> AgentResult<TaskOutcome> {
        let mut request = request;
        let resumed = request.resume.is_some();
        let (mut task, key, session) = if let Some(id) = request.resume.as_deref() {
            let task = self
                .tasks
                .load(id)?
                .ok_or_else(|| AgentError::BadRequest(format!("任务 {id} 不存在")))?;
            if task.status == TaskStatus::Completed {
                return Ok(TaskOutcome {
                    reply: task.result.clone(),
                    task,
                    stop_reason: Some("completed".to_owned()),
                });
            }
            let key = ChatKey::new(task.chat_id, task.topic_id);
            let session = store.ensure(&key, &session_title(&task.goal))?;
            if let Some(input) = request.user_input.take() {
                store.append(&key, &[ChatMessage::user(input, crate::unix_now())])?;
            }
            let session = store.load(&key)?.unwrap_or(session);
            request.goal = task.goal.clone();
            request.acceptance = task.acceptance.clone();
            let task = self.tasks.update(id, |current| {
                if !current.status.is_terminal() {
                    current.status = TaskStatus::Running;
                    current.error = None;
                    current.finished_at = 0;
                    current.feedback.clear();
                }
            })?;
            (task, key, session)
        } else {
            let goal = request.goal.trim();
            if goal.is_empty() {
                return Err(AgentError::BadRequest("任务目标不能为空".to_owned()));
            }
            let key = resolve_task_key(store, &request)?;
            let session = store.ensure(&key, &session_title(goal))?;
            let mut task = self.tasks.create(NewTask {
                chat_id: key.chat_id,
                topic_id: key.topic_id,
                session_id: session.id.clone(),
                origin_message_id: request.origin_message_id,
                goal: goal.to_owned(),
                acceptance: request.acceptance.clone(),
                budget: request.budget.clone(),
                meta: Some(json!({ "source": "task-runtime" })),
            })?;
            task.status = TaskStatus::Running;
            task.started_at = task.created_at;
            let task = self.tasks.update(&task.id, |current| {
                current.status = TaskStatus::Running;
                current.started_at = current.created_at;
            })?;
            (task, key, session)
        };

        if task.session_id.trim().is_empty() {
            task.session_id = session.id.clone();
        }
        self.tasks.append_trace(
            &task.id,
            if resumed {
                TraceKind::User
            } else {
                TraceKind::Started
            },
            if resumed {
                "恢复任务"
            } else {
                "任务开始"
            },
            json!({
                "goal": task.goal,
                "acceptance": task.acceptance,
                "resumed": resumed,
            }),
        )?;

        let resolved_model = self.gateway.resolve_model(request.model.as_deref());
        let model = resolved_model.requested_id();
        let max_tokens = request
            .max_tokens
            .or(resolved_model.budget.response_max_tokens);
        let protocol = self.gateway.protocol();
        let deny = task_denylist(&self.config);
        let catalog = ToolCatalog::load(
            &self.host,
            &deny,
            resolved_model.budget.tool_result_max_chars,
            resolved_model.budget.tool_result_page_chars,
            true,
            true,
            &self.registry,
            Arc::clone(&self.artifacts),
        )
        .retain_allowed(&task.budget.allowed_tools);
        let catalog = (!catalog.is_empty()).then_some(catalog);
        let definitions = append_control_definition(
            protocol,
            catalog.as_ref().and_then(|c| c.definitions(protocol)),
        );

        let base_elapsed = task.usage.elapsed_ms;
        let run_started = Instant::now();
        let mut last_progress = task.progress.clone();
        let mut no_progress = 0u32;
        let mut reply: String;
        let stop_reason: Option<String>;
        let mut verification_note: Option<String> = None;

        loop {
            if let Some(current) = self.tasks.load(&task.id)?
                && current.status == TaskStatus::Cancelled
            {
                task = current;
                reply = "任务已取消。".to_owned();
                stop_reason = Some("cancelled".to_owned());
                break;
            }

            task.usage.elapsed_ms = base_elapsed.saturating_add(
                run_started
                    .elapsed()
                    .as_millis()
                    .try_into()
                    .unwrap_or(u64::MAX),
            );
            if let Some(reason) = task_budget_reason(&task) {
                task.status = TaskStatus::Failed;
                task.error = Some(reason.clone());
                task.feedback = reason.clone();
                reply = format!("任务因预算耗尽而停止：{reason}");
                stop_reason = Some("budget".to_owned());
                self.persist_task(&task)?;
                self.tasks.append_trace(
                    &task.id,
                    TraceKind::Failed,
                    &reason,
                    json!({ "budget": true }),
                )?;
                break;
            }
            if task.budget.max_consecutive_failures > 0
                && task.usage.consecutive_failures >= task.budget.max_consecutive_failures
            {
                let reason = format!(
                    "连续 {} 次工具 / 步骤失败，已停止",
                    task.usage.consecutive_failures
                );
                task.status = TaskStatus::Failed;
                task.error = Some(reason.clone());
                task.feedback = reason.clone();
                reply = reason.clone();
                stop_reason = Some("tool_failures".to_owned());
                self.persist_task(&task)?;
                self.tasks
                    .append_trace(&task.id, TraceKind::Failed, &reason, json!({}))?;
                break;
            }

            task.status = TaskStatus::Running;
            task.usage.steps = task.usage.steps.saturating_add(1);
            self.persist_task(&task)?;
            self.tasks.append_trace(
                &task.id,
                TraceKind::Step,
                &format!("第 {} 步", task.usage.steps),
                json!({ "progress": task.progress, "plan": task.plan }),
            )?;

            let messages = self.task_messages(&task, &session, request.system_prompt.as_deref())?;
            let step = match self.complete_task_step(
                &mut task,
                catalog.as_ref(),
                &definitions,
                messages,
                model,
                max_tokens,
            ) {
                Ok(step) => step,
                Err(error) => {
                    let reason = format!("执行失败：{error}");
                    task.status = TaskStatus::Failed;
                    task.error = Some(reason.clone());
                    task.feedback = reason.clone();
                    reply = reason.clone();
                    stop_reason = Some("error".to_owned());
                    self.persist_task(&task)?;
                    self.tasks
                        .append_trace(&task.id, TraceKind::Failed, &reason, json!({}))?;
                    break;
                }
            };
            task.usage.prompt_tokens = task.usage.prompt_tokens.saturating_add(step.prompt_tokens);
            task.usage.completion_tokens = task
                .usage
                .completion_tokens
                .saturating_add(step.completion_tokens);
            task.usage.total_tokens = task.usage.total_tokens.saturating_add(step.total_tokens);
            if let Some(model) = &step.model {
                task.meta["last_model"] = json!(model);
            }

            if let Some(plan) = &step.decision.plan {
                task.plan = plan.clone();
            }
            if let Some(current_step) = step.decision.current_step {
                task.current_step = current_step;
                for (index, item) in task.plan.iter_mut().enumerate() {
                    if index + 1 == current_step {
                        item.status = StepStatus::InProgress;
                    }
                }
            }
            if !step.decision.progress.trim().is_empty() {
                task.progress = step.decision.progress.clone();
            }
            append_evidence(&mut task.evidence, &step.decision.evidence);
            self.persist_task(&task)?;
            self.tasks.append_trace(
                &task.id,
                TraceKind::Decision,
                &format!(
                    "{}：{}",
                    step.decision.status.as_str(),
                    step.decision.progress
                ),
                json!({
                    "status": step.decision.status.as_str(),
                    "reply": step.decision.reply,
                    "reason": step.decision.reason,
                    "evidence": step.decision.evidence,
                    "tool_errors": step.tool_errors,
                    "turns": step.turns,
                    "assistant_text": step.text,
                }),
            )?;

            match step.decision.status {
                DecisionStatus::Continue => {
                    let progress = task.progress.trim().to_owned();
                    if progress.is_empty() {
                        task.usage.consecutive_failures =
                            task.usage.consecutive_failures.saturating_add(1);
                        task.feedback = "continue 必须填写 progress，说明这一步做了什么".to_owned();
                        no_progress = no_progress.saturating_add(1);
                        self.persist_task(&task)?;
                        if no_progress >= 3 {
                            task.status = TaskStatus::Failed;
                            task.error = Some("连续 3 步没有有效进展".to_owned());
                            reply = task.error.clone().unwrap_or_default();
                            stop_reason = Some("no_progress".to_owned());
                            self.persist_task(&task)?;
                            break;
                        }
                        continue;
                    }
                    if progress == last_progress {
                        no_progress = no_progress.saturating_add(1);
                    } else {
                        no_progress = 0;
                        last_progress = progress;
                    }
                    if no_progress >= 3 {
                        let reason = "连续 3 步 progress 没有变化，判定为原地空转".to_owned();
                        task.status = TaskStatus::Failed;
                        task.error = Some(reason.clone());
                        reply = reason.clone();
                        stop_reason = Some("no_progress".to_owned());
                        self.persist_task(&task)?;
                        self.tasks
                            .append_trace(&task.id, TraceKind::Failed, &reason, json!({}))?;
                        break;
                    }
                    task.feedback.clear();
                    self.persist_task(&task)?;
                    continue;
                }
                DecisionStatus::Done => {
                    let final_reply = step.decision.reply.clone().unwrap_or_default();
                    if step.tool_errors > 0 {
                        task.usage.consecutive_failures =
                            task.usage.consecutive_failures.saturating_add(1);
                        task.feedback = format!(
                            "done 被拒绝：本轮有 {} 个工具失败；先处理失败或换一条路径，再提交完成",
                            step.tool_errors
                        );
                        no_progress = no_progress.saturating_add(1);
                        self.persist_task(&task)?;
                        self.tasks.append_trace(
                            &task.id,
                            TraceKind::Note,
                            &task.feedback,
                            json!({}),
                        )?;
                        if no_progress >= 3 {
                            let reason = "完成请求连续被拒绝，任务未取得可验证结果".to_owned();
                            task.status = TaskStatus::Failed;
                            task.error = Some(reason.clone());
                            reply = reason;
                            stop_reason = Some("verification_rejected".to_owned());
                            self.persist_task(&task)?;
                            break;
                        }
                        continue;
                    }
                    if task.usage.tool_calls > 0 && task.evidence.is_empty() {
                        task.usage.consecutive_failures =
                            task.usage.consecutive_failures.saturating_add(1);
                        task.feedback =
                            "done 被拒绝：执行过工具但没有 evidence；请给出可核对的观测或产物引用"
                                .to_owned();
                        no_progress = no_progress.saturating_add(1);
                        self.persist_task(&task)?;
                        self.tasks.append_trace(
                            &task.id,
                            TraceKind::Note,
                            &task.feedback,
                            json!({}),
                        )?;
                        if no_progress >= 3 {
                            let reason = "完成请求连续缺少证据，任务无法验收".to_owned();
                            task.status = TaskStatus::Failed;
                            task.error = Some(reason.clone());
                            reply = reason;
                            stop_reason = Some("verification_rejected".to_owned());
                            self.persist_task(&task)?;
                            break;
                        }
                        continue;
                    }
                    if final_reply.trim().is_empty() {
                        task.usage.consecutive_failures =
                            task.usage.consecutive_failures.saturating_add(1);
                        task.feedback = "done 缺少最终 reply".to_owned();
                        self.persist_task(&task)?;
                        continue;
                    }
                    task.result = final_reply.clone();
                    if task.budget.verify {
                        task.status = TaskStatus::Verifying;
                        self.persist_task(&task)?;
                        self.tasks.append_trace(
                            &task.id,
                            TraceKind::Verification,
                            "启动独立完成校验",
                            json!({}),
                        )?;
                        match self.verify_task(&task, &request) {
                            Ok(run) => {
                                task.usage.verification_calls =
                                    task.usage.verification_calls.saturating_add(1);
                                task.usage.prompt_tokens =
                                    task.usage.prompt_tokens.saturating_add(run.prompt_tokens);
                                task.usage.completion_tokens = task
                                    .usage
                                    .completion_tokens
                                    .saturating_add(run.completion_tokens);
                                task.usage.total_tokens =
                                    task.usage.total_tokens.saturating_add(run.total_tokens);
                                if let Some(model) = &run.model {
                                    task.meta["verifier_model"] = json!(model);
                                }
                                self.tasks.append_trace(
                                    &task.id,
                                    TraceKind::Verification,
                                    if run.verdict.complete {
                                        "校验通过"
                                    } else {
                                        "校验未通过"
                                    },
                                    json!({
                                        "complete": run.verdict.complete,
                                        "missing": run.verdict.missing,
                                        "reason": run.verdict.reason,
                                    }),
                                )?;
                                if !run.verdict.complete {
                                    task.status = TaskStatus::Running;
                                    task.usage.consecutive_failures =
                                        task.usage.consecutive_failures.saturating_add(1);
                                    task.feedback = format!(
                                        "完成校验未通过：{}。缺失：{}",
                                        run.verdict.reason,
                                        if run.verdict.missing.is_empty() {
                                            "未列出".to_owned()
                                        } else {
                                            run.verdict.missing.join("；")
                                        }
                                    );
                                    no_progress = no_progress.saturating_add(1);
                                    self.persist_task(&task)?;
                                    if no_progress >= 3 {
                                        let reason = "完成校验连续未通过，任务终止".to_owned();
                                        task.status = TaskStatus::Failed;
                                        task.error = Some(reason.clone());
                                        reply = reason;
                                        stop_reason = Some("verification_rejected".to_owned());
                                        self.persist_task(&task)?;
                                        break;
                                    }
                                    continue;
                                }
                            }
                            Err(error) => {
                                verification_note =
                                    Some(format!("独立校验不可用，按已提交结果收口：{error}"));
                                self.tasks.append_trace(
                                    &task.id,
                                    TraceKind::Note,
                                    verification_note.as_deref().unwrap_or(""),
                                    json!({ "error": error.to_string() }),
                                )?;
                            }
                        }
                    }
                    task.status = TaskStatus::Completed;
                    task.result = final_reply.clone();
                    task.finished_at = crate::unix_now();
                    reply = final_reply;
                    stop_reason = Some("completed".to_owned());
                    self.persist_task(&task)?;
                    break;
                }
                DecisionStatus::NeedUser => {
                    task.status = TaskStatus::WaitingUser;
                    reply = step
                        .decision
                        .reply
                        .clone()
                        .unwrap_or_else(|| "任务需要你补充信息后才能继续。".to_owned());
                    stop_reason = Some("need_user".to_owned());
                    self.persist_task(&task)?;
                    break;
                }
                DecisionStatus::Failed => {
                    let reason = step
                        .decision
                        .reason
                        .clone()
                        .unwrap_or_else(|| "模型判定任务无法完成".to_owned());
                    task.status = TaskStatus::Failed;
                    task.error = Some(reason.clone());
                    reply = reason.clone();
                    stop_reason = Some("failed".to_owned());
                    self.persist_task(&task)?;
                    self.tasks
                        .append_trace(&task.id, TraceKind::Failed, &reason, json!({}))?;
                    break;
                }
            }
        }

        if !task.status.is_terminal() && task.status != TaskStatus::WaitingUser {
            task.status = TaskStatus::Failed;
            task.error = Some("任务循环意外结束".to_owned());
            if reply.trim().is_empty() {
                reply = "任务循环意外结束，未取得结果。".to_owned();
            }
        }
        task.usage.elapsed_ms = base_elapsed.saturating_add(
            run_started
                .elapsed()
                .as_millis()
                .try_into()
                .unwrap_or(u64::MAX),
        );
        self.persist_task(&task)?;
        if let Some(note) = verification_note {
            task.feedback = note;
            self.persist_task(&task)?;
        }
        let kind = match task.status {
            TaskStatus::Completed => TraceKind::Completed,
            TaskStatus::Cancelled => TraceKind::Cancelled,
            TaskStatus::WaitingUser => TraceKind::Note,
            _ => TraceKind::Failed,
        };
        self.tasks.append_trace(
            &task.id,
            kind,
            &task.result,
            json!({ "status": task.status.as_str() }),
        )?;

        if reply.trim().is_empty() {
            reply = match task.status {
                TaskStatus::Completed => task.result.clone(),
                TaskStatus::Failed => task.error.clone().unwrap_or_default(),
                TaskStatus::Cancelled => "任务已取消。".to_owned(),
                _ => "任务已暂停。".to_owned(),
            };
        }
        let now = crate::unix_now();
        let messages = if resumed {
            vec![ChatMessage::assistant(reply.as_str(), now)]
        } else {
            vec![
                ChatMessage::user(task.goal.as_str(), now),
                ChatMessage::assistant(reply.as_str(), now),
            ]
        };
        store.append(&key, &messages)?;
        let task = self.tasks.load(&task.id)?.unwrap_or(task);
        Ok(TaskOutcome {
            reply,
            task,
            stop_reason,
        })
    }

    /// 保存任务（终态文件优先，运行器不会覆盖用户取消）。
    fn persist_task(&self, task: &Task) -> AgentResult<()> {
        self.tasks.update(&task.id, |current| {
            if !current.status.is_terminal() {
                let mut next = task.clone();
                next.id = current.id.clone();
                *current = next;
            }
        })?;
        Ok(())
    }

    /// 组装一步任务上下文：目标 / 计划 / 进度 / 近期轨迹 + 会话摘要。
    fn task_messages(
        &self,
        task: &Task,
        session: &Session,
        system_prompt: Option<&str>,
    ) -> AgentResult<Vec<Value>> {
        let mut system = self.prompt_builder(system_prompt).system;
        system.push_str(TASK_PROTOCOL);
        system.push_str("\n## 当前任务状态\n");
        system.push_str(&task.state_text());
        if !session.summary.trim().is_empty() {
            system.push_str("\n## 会话压缩摘要\n");
            system.push_str(&clip_text(&session.summary, 4_000));
            system.push('\n');
        }
        let recent: Vec<String> = session
            .messages
            .iter()
            .rev()
            .take(6)
            .rev()
            .map(|message| {
                format!(
                    "{}：{}",
                    if message.role == "assistant" {
                        "助手"
                    } else {
                        "用户"
                    },
                    clip_text(&message.content, 800)
                )
            })
            .collect();
        if !recent.is_empty() {
            system.push_str("\n## 最近会话\n");
            system.push_str(&recent.join("\n"));
            system.push('\n');
        }

        let trace = self
            .tasks
            .trace_tail(&task.id, consts::TASK_CONTEXT_TRACE_EVENTS)
            .unwrap_or_default();
        let trace_text = render_trace(&trace, consts::TASK_CONTEXT_MAX_CHARS / 2);
        let mut user = String::new();
        if task.usage.steps == 1 {
            user.push_str("开始执行这个任务。先判断是否需要工具，再逐步推进。\n");
        } else {
            user.push_str("继续执行下一步。先看运行时反馈和最近轨迹，不要重复已经失败的路径。\n");
        }
        if !trace_text.is_empty() {
            user.push_str("\n[最近轨迹]\n");
            user.push_str(&trace_text);
            user.push('\n');
        }
        user.push_str(&format!(
            "\n结束本轮前必须调用 `{CONTROL_TOOL}`：continue / done / need_user / failed。"
        ));
        let mut messages = Vec::with_capacity(2);
        if !system.trim().is_empty() {
            messages.push(json!({ "role": "system", "content": system }));
        }
        messages.push(json!({ "role": "user", "content": user }));
        Ok(messages)
    }

    /// 一步工具内循环：一直执行工具，直到模型通过控制工具提交决定。
    fn complete_task_step(
        &self,
        task: &mut Task,
        catalog: Option<&ToolCatalog>,
        definitions: &Value,
        mut messages: Vec<Value>,
        model: Option<&str>,
        max_tokens: Option<u32>,
    ) -> AgentResult<StepRun> {
        let protocol = self.gateway.protocol();
        let mut protocol_misses = 0u32;
        let mut turns = 0u32;
        let mut prompt_tokens = 0u64;
        let mut completion_tokens = 0u64;
        let mut total_tokens = 0u64;
        let mut model_used = None;
        let mut last_text = String::new();
        let mut tool_errors = 0u32;

        loop {
            let completion =
                self.chat_with_retry(messages.clone(), model, max_tokens, None, Some(definitions))?;
            let (prompt, completion_tokens_this, total) = usage_tokens(&completion.usage);
            prompt_tokens = prompt_tokens.saturating_add(prompt);
            completion_tokens = completion_tokens.saturating_add(completion_tokens_this);
            total_tokens = total_tokens.saturating_add(total);
            turns = turns.saturating_add(1);
            model_used = completion.model.clone().or(model_used);

            if completion.tool_calls.is_empty() {
                let content = completion.content.trim().to_owned();
                if !content.is_empty() {
                    last_text = content.clone();
                    self.tasks.append_trace(
                        &task.id,
                        TraceKind::Assistant,
                        &content,
                        json!({ "tool_calls": 0, "finish_reason": completion.finish_reason }),
                    )?;
                    messages.push(json!({ "role": "assistant", "content": content }));
                }
                protocol_misses = protocol_misses.saturating_add(1);
                if protocol_misses >= 3 {
                    return Err(AgentError::Gateway(format!(
                        "模型连续 {protocol_misses} 轮没有调用控制工具 `{CONTROL_TOOL}`"
                    )));
                }
                messages.push(json!({
                    "role": "user",
                    "content": format!(
                        "你还没有提交任务决定。现在必须调用 `{CONTROL_TOOL}`，用 status=continue / done / need_user / failed 明确下一步。"
                    )
                }));
                continue;
            }

            self.tasks.append_trace(
                &task.id,
                TraceKind::Assistant,
                &completion.content,
                json!({
                    "tool_calls": completion.tool_calls.iter().map(|call| call.name.clone()).collect::<Vec<_>>(),
                    "finish_reason": completion.finish_reason,
                }),
            )?;
            if !completion.content.trim().is_empty() {
                last_text = completion.content.clone();
            }
            messages.extend(assistant_entries(
                protocol,
                &completion.content,
                &completion.tool_calls,
            ));

            let mut outputs = Vec::with_capacity(completion.tool_calls.len());
            let mut decision: Option<TaskDecision> = None;
            let mut fatal: Option<String> = None;

            for call in &completion.tool_calls {
                if call.name == CONTROL_TOOL {
                    match parse_decision(&call.arguments_value()) {
                        Ok(parsed) => {
                            outputs.push(parsed.ack());
                            decision = Some(parsed);
                        }
                        Err(error) => {
                            protocol_misses = protocol_misses.saturating_add(1);
                            outputs.push(error_text(&format!("控制工具入参不合法：{error}")));
                        }
                    }
                    continue;
                }

                if task.budget.max_tool_calls > 0
                    && task.usage.tool_calls >= task.budget.max_tool_calls
                {
                    fatal = Some(format!(
                        "工具调用预算耗尽（{} 次）",
                        task.budget.max_tool_calls
                    ));
                    outputs.push(error_text("工具调用预算已耗尽，不再执行"));
                    continue;
                }
                let Some(catalog) = catalog else {
                    outputs.push(error_text(&format!(
                        "工具 {} 不在本轮可用清单里",
                        call.name
                    )));
                    continue;
                };

                self.tasks.append_trace(
                    &task.id,
                    TraceKind::ToolCall,
                    &format!("调用 {}", call.name),
                    json!({
                        "name": call.name,
                        "arguments": call.arguments,
                    }),
                )?;
                let started = Instant::now();
                let output = catalog.call(&call.name, &call.arguments);
                let elapsed_ms = started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
                task.usage.tool_calls = task.usage.tool_calls.saturating_add(1);
                let failed = tool_output_failed(&output);
                if failed {
                    tool_errors = tool_errors.saturating_add(1);
                    task.usage.consecutive_failures =
                        task.usage.consecutive_failures.saturating_add(1);
                    self.tasks.append_trace(
                        &task.id,
                        TraceKind::ToolError,
                        &format!("{} 失败（{} ms）", call.name, elapsed_ms),
                        json!({ "name": call.name, "output": output }),
                    )?;
                } else {
                    task.usage.consecutive_failures = 0;
                    self.tasks.append_trace(
                        &task.id,
                        TraceKind::ToolResult,
                        &format!("{} 完成（{} ms）", call.name, elapsed_ms),
                        json!({ "name": call.name, "output": output }),
                    )?;
                }
                outputs.push(output);
            }

            if let Some(decision) = decision {
                return Ok(StepRun {
                    decision,
                    prompt_tokens,
                    completion_tokens,
                    total_tokens,
                    turns,
                    tool_errors,
                    model: model_used,
                    text: last_text,
                });
            }
            if let Some(reason) = fatal {
                return Err(AgentError::Gateway(reason));
            }
            messages.extend(result_entries(protocol, &completion.tool_calls, &outputs));
        }
    }

    /// 独立完成校验：只看目标 / 验收 / 结果 / 证据，不再下发工具。
    fn verify_task(&self, task: &Task, request: &TaskRequest) -> AgentResult<VerificationRun> {
        let trace = self
            .tasks
            .trace_tail(&task.id, consts::TASK_CONTEXT_TRACE_EVENTS)
            .unwrap_or_default();
        let user = format!(
            "## 任务\n{}\n\n## 验收条件\n{}\n\n## 提交结果\n{}\n\n## 证据\n{}\n\n## 最近轨迹\n{}\n",
            task.goal,
            if task.acceptance.trim().is_empty() {
                "（未显式给出，按目标本身判断）"
            } else {
                &task.acceptance
            },
            task.result,
            if task.evidence.is_empty() {
                "（无）".to_owned()
            } else {
                task.evidence
                    .iter()
                    .map(|item| format!("- {}", clip_text(item, 500)))
                    .collect::<Vec<_>>()
                    .join("\n")
            },
            render_trace(&trace, consts::TASK_CONTEXT_MAX_CHARS / 2),
        );
        let messages = vec![
            json!({ "role": "system", "content": VERIFY_PROTOCOL }),
            json!({ "role": "user", "content": user }),
        ];
        let completion = self.chat_with_retry(
            messages,
            request.model.as_deref(),
            Some(800),
            Some(0.0),
            None,
        )?;
        let (prompt_tokens, completion_tokens, total_tokens) = usage_tokens(&completion.usage);
        let verdict = parse_verdict(&completion.content).map_err(|error| {
            AgentError::Gateway(format!(
                "校验器输出不可解析：{error}；原文：{}",
                clip_text(&completion.content, 2_000)
            ))
        })?;
        Ok(VerificationRun {
            verdict,
            prompt_tokens,
            completion_tokens,
            total_tokens,
            model: completion.model,
        })
    }

    /// 无会话的直通完成（API `chat` 用）：不读也不写会话历史，但**照常带工具**。
    pub fn complete_messages(
        &self,
        messages: Vec<Value>,
        model: Option<&str>,
        max_tokens: Option<u32>,
    ) -> AgentResult<Completion> {
        let resolved_model = self.gateway.resolve_model(model);
        let model = resolved_model.requested_id().or(model);
        let max_tokens = max_tokens.or(resolved_model.budget.response_max_tokens);
        let catalog = self.tool_catalog(&resolved_model.budget);
        let mut tool_loop = ToolLoopMonitor::default();
        let (completion, _, _) = self.complete_with_tools(
            catalog.as_ref(),
            messages,
            model,
            max_tokens,
            None,
            &mut tool_loop,
        )?;
        Ok(completion)
    }

    /// 把会话历史压成一份摘要（类似 harness 的 compaction）。
    ///
    /// 流程：读会话 → 拼转录（已有摘要作为「先前摘要」并入）→ 一次不带工具的网关调用
    /// → 用摘要替换历史（消息清空，摘要留在会话里，后续每轮自动注入）。
    /// **失败不落盘**：压缩失败时原历史一条不动。
    pub fn compress(&self, store: &SessionStore, key: &ChatKey) -> AgentResult<Compression> {
        let Some(session) = store.load(key)? else {
            return Err(AgentError::BadRequest(format!(
                "会话 {} 不存在",
                key.file_stem()
            )));
        };
        if session.messages.is_empty() && session.summary.trim().is_empty() {
            return Err(AgentError::BadRequest(
                "当前会话没有可压缩的历史".to_owned(),
            ));
        }
        let resolved_model = self.gateway.resolve_model(None);
        let model = resolved_model.requested_id();
        let budget = resolved_model.budget;
        let transcript = compact::transcript(&session.summary, &session.messages, &budget);
        let messages = compact::request_messages(&transcript);
        let completion = self.chat_with_retry(
            messages,
            model,
            Some(budget.compact_max_tokens),
            Some(consts::COMPACT_TEMPERATURE),
            None,
        )?;
        let summary = compact::normalize_summary(&completion.content, &budget);
        if summary.is_empty() {
            return Err(empty_completion(&completion));
        }
        let removed = session.messages.len();
        store.apply_summary(key, &summary, removed)?;
        Ok(Compression {
            session: session.id,
            removed,
            summary,
        })
    }

    /// 带重试的同步调用：首轮 + 内置重试次数（配置类错误不重试，重试也没用）。
    fn chat_with_retry(
        &self,
        messages: Vec<Value>,
        model: Option<&str>,
        max_tokens: Option<u32>,
        temperature: Option<f64>,
        tools: Option<&Value>,
    ) -> AgentResult<Completion> {
        let mut attempt = 0u32;
        loop {
            match self
                .gateway
                .chat(messages.clone(), model, max_tokens, temperature, tools)
            {
                Ok(completion) => return Ok(completion),
                Err(error) => {
                    if attempt >= consts::RETRY_TIMES || !retryable(&error) {
                        return Err(error);
                    }
                    attempt += 1;
                    self.host.info(&format!(
                        "agent: 推理失败，第 {attempt}/{} 次重试：{error}",
                        consts::RETRY_TIMES
                    ));
                    std::thread::sleep(Duration::from_millis(consts::RETRY_DELAY_MS));
                }
            }
        }
    }

    /// 带工具的一轮完成：模型要调工具就执行、回填，再问一次，直到它给出文本。
    ///
    /// 不设固定轮数。`loopwatch` 判定「同一个工具持续返回同一个结果」后，本轮
    /// **不再下发工具**再问一次：模型没有了工具，只能基于已有信息给出结论。
    ///
    /// 返回（最终完成结果, 执行的工具调用轮数, 停滞原因）。
    fn complete_with_tools(
        &self,
        catalog: Option<&ToolCatalog>,
        messages: Vec<Value>,
        model: Option<&str>,
        max_tokens: Option<u32>,
        temperature: Option<f64>,
        tool_loop: &mut ToolLoopMonitor,
    ) -> AgentResult<(Completion, u32, Option<String>)> {
        let protocol = self.gateway.protocol();
        let definitions = catalog.and_then(|catalog| catalog.definitions(protocol));
        if definitions.is_none() {
            let completion =
                self.chat_with_retry(messages, model, max_tokens, temperature, None)?;
            return Ok((completion, 0, None));
        }
        let mut messages = messages;
        let mut used = 0u32;
        let mut stop_reason: Option<String> = None;
        loop {
            let tools = if stop_reason.is_none() {
                definitions.as_ref()
            } else {
                None
            };
            let mut completion =
                self.chat_with_retry(messages.clone(), model, max_tokens, temperature, tools)?;
            if completion.tool_calls.is_empty() {
                if let Some(reason) = &stop_reason
                    && completion.content.trim().is_empty()
                {
                    completion.content = stop_fallback(reason);
                }
                return Ok((completion, used, stop_reason));
            }
            let Some(catalog) = catalog else {
                // 没下发工具却收到工具调用：协议错配或上游缓存，原样交回调用方。
                return Ok((completion, used, stop_reason));
            };
            if let Some(reason) = &stop_reason {
                // 已经停止下发工具，上游仍返回调用：不再执行，直接交回 / 给兜底文本。
                self.host.warn(&format!(
                    "agent: {reason}，但上游仍返回 {} 个工具调用，已忽略",
                    completion.tool_calls.len()
                ));
                if completion.content.trim().is_empty() {
                    completion.content = stop_fallback(reason);
                }
                return Ok((completion, used, stop_reason));
            }
            used += 1;
            messages.extend(assistant_entries(
                protocol,
                &completion.content,
                &completion.tool_calls,
            ));
            let mut outputs = Vec::with_capacity(completion.tool_calls.len());
            let mut newly_stopped: Option<String> = None;
            for call in &completion.tool_calls {
                if newly_stopped.is_some() {
                    outputs.push(
                        json!({
                            "ok": false,
                            "error": "检测到工具重复调用，本轮已自动停止执行剩余工具"
                        })
                        .to_string(),
                    );
                    continue;
                }
                let output = catalog.call(&call.name, &call.arguments);
                self.host.info(&format!(
                    "agent: 调用工具 {}（回填 {} 字节）",
                    call.name,
                    output.len()
                ));
                let signal = tool_loop.observe(&call.name, &call.arguments, &output);
                if signal.repeat > 1 {
                    self.host.info(&format!(
                        "agent: 工具 {} 连续第 {} 次返回相同结果",
                        call.name, signal.repeat
                    ));
                }
                if signal.tripped {
                    let reason =
                        format!("工具 {} 连续 {} 次返回相同结果", call.name, signal.repeat);
                    self.host
                        .warn(&format!("agent: {reason}，已自动停止继续调用工具"));
                    newly_stopped = Some(reason);
                }
                outputs.push(output);
            }
            messages.extend(result_entries(protocol, &completion.tool_calls, &outputs));
            if let Some(reason) = newly_stopped {
                append_monitor_notice(&mut messages, protocol, &monitor_notice(&reason));
                stop_reason = Some(reason);
            }
        }
    }

    /// 流式跑一轮：网关支持 stream 时走真 token 流，每块文本回调一次 sink。
    ///
    /// - on_connected：网关流**连通后**回调（占位符放这里，而不是收到消息就发）；
    /// - sink 返回 false 表示调用方要求停止：取消网关流并带 cancelled = true 返回；
    /// - 失败按内置重试次数重试：开流失败、或还没收到任何文本就出错时整轮重试；
    ///   已经有部分文本后出错不再重试（避免重复回答），把已收到的部分交给调用方。
    pub fn run_stream(
        &self,
        store: &SessionStore,
        request: &TurnRequest,
        on_connected: &mut dyn FnMut(),
        sink: &mut dyn FnMut(&str) -> bool,
    ) -> AgentResult<StreamOutcome> {
        let user_text = request.user_text.trim();
        if user_text.is_empty() {
            return Err(AgentError::BadRequest("用户消息为空".to_owned()));
        }
        // 带工具的回合不能走网关真流式：流式通道只透传文本增量，模型要调工具时
        // 那一轮没有任何文本（调用块被丢弃），等下去只会超时。退回「同步跑完 +
        // 分块回放」，注意这里没有连接可等，占位符一开始就发。
        if self.tools_active() {
            return self.replay_stream(store, request, on_connected, sink);
        }

        let key = resolve_key(store, request)?;
        let session = match store.load(&key)? {
            Some(session) => session,
            None => store.ensure(&key, &session_title(user_text))?,
        };
        let builder = self.prompt_builder(request.system_prompt.as_deref());
        let messages = builder.messages(&session.messages, &session.summary, user_text);
        let resolved_model = self.gateway.resolve_model(request.model.as_deref());
        let model = resolved_model.requested_id();
        let max_tokens = request
            .max_tokens
            .or(resolved_model.budget.response_max_tokens);
        let body = self
            .gateway
            // 走到这里说明这一轮不带工具（带工具的分支在函数开头就回放了）。
            .chat_body(messages, model, max_tokens, None, None);
        let total = Duration::from_millis(consts::STREAM_TIMEOUT_MS);
        let idle = Duration::from_millis(consts::STREAM_IDLE_TIMEOUT_MS);
        let poll = Duration::from_millis(consts::STREAM_POLL_MS);
        let mut attempt = 0u32;

        loop {
            let stream_id = match self.gateway.stream_chat(body.clone()) {
                Ok(id) => id,
                Err(error) => {
                    if attempt < consts::RETRY_TIMES && retryable(&error) {
                        attempt += 1;
                        self.host.info(&format!(
                            "agent: 开流失败，第 {attempt}/{} 次重试：{error}",
                            consts::RETRY_TIMES
                        ));
                        std::thread::sleep(Duration::from_millis(consts::RETRY_DELAY_MS));
                        continue;
                    }
                    return Err(error);
                }
            };
            // 连通之后才回调：占位符在这里发，而不是收到消息就发。
            on_connected();

            let deadline = Instant::now() + total;
            let mut last_progress = Instant::now();
            let mut reply = String::new();
            let mut model_used = None;
            let mut usage = Value::Null;
            let mut cursor = 0u64;
            let mut cancelled = false;
            let mut error: Option<String> = None;

            loop {
                if Instant::now() >= deadline {
                    let _ = self.gateway.cancel_stream(stream_id);
                    error = Some("流式总超时".to_owned());
                    break;
                }
                if last_progress.elapsed() >= idle {
                    let _ = self.gateway.cancel_stream(stream_id);
                    error = Some("流式空闲超时".to_owned());
                    break;
                }
                match self.gateway.poll_stream(stream_id, cursor) {
                    Ok(polled) => {
                        cursor = polled.cursor;
                        let mut stop = false;
                        for chunk in &polled.chunks {
                            reply.push_str(chunk);
                            last_progress = Instant::now();
                            if !sink(chunk) {
                                stop = true;
                                break;
                            }
                        }
                        if stop {
                            let _ = self.gateway.cancel_stream(stream_id);
                            cancelled = true;
                            break;
                        }
                        if let Some(reason) = polled.error {
                            error = Some(reason);
                            break;
                        }
                        if polled.cancelled {
                            cancelled = true;
                            break;
                        }
                        if polled.done {
                            model_used = polled.model;
                            usage = polled.usage;
                            break;
                        }
                    }
                    Err(failure) => {
                        error = Some(failure.to_string());
                        break;
                    }
                }
                std::thread::sleep(poll);
            }
            if cancelled {
                let _ = self.gateway.cancel_stream(stream_id);
                return Ok(StreamOutcome {
                    reply,
                    session: session.id,
                    cancelled: true,
                    error: None,
                    model: model_used.or_else(|| configured_model(model, &self.config)),
                    usage,
                });
            }
            if let Some(reason) = error {
                // 还没吐字就失败：整轮重试；已经有内容就不再重试（避免重复回答）。
                if reply.trim().is_empty() && attempt < consts::RETRY_TIMES {
                    attempt += 1;
                    self.host.info(&format!(
                        "agent: 流式中断且没有内容，第 {attempt}/{} 次重试：{reason}",
                        consts::RETRY_TIMES
                    ));
                    std::thread::sleep(Duration::from_millis(consts::RETRY_DELAY_MS));
                    continue;
                }
                return Ok(StreamOutcome {
                    reply,
                    session: session.id,
                    cancelled: false,
                    error: Some(reason),
                    model: model_used.or_else(|| configured_model(model, &self.config)),
                    usage,
                });
            }

            // 只有正常结束且非空才落历史。
            let now = crate::unix_now();
            store.append(
                &key,
                &[
                    ChatMessage::user(user_text, now),
                    ChatMessage::assistant(reply.as_str(), now),
                ],
            )?;
            return Ok(StreamOutcome {
                reply,
                session: session.id,
                cancelled: false,
                error: None,
                model: model_used.or_else(|| configured_model(model, &self.config)),
                usage,
            });
        }
    }

    /// 循环模式：靠最后一段文本的 DONE 标记收敛；不传 `max_turns` 时不封顶，
    /// 模型连续复读同一段文本时由 `loopwatch` 自动收口。
    fn run_loop(
        &self,
        mut messages: Vec<Value>,
        model: Option<&str>,
        max_tokens: Option<u32>,
        temperature: Option<f64>,
        max_turns: Option<u32>,
        catalog: Option<&ToolCatalog>,
    ) -> AgentResult<TurnDraft> {
        let limit = max_turns.map(|turns| turns.max(1));
        let mut turns = 0u32;
        let mut tool_calls = 0u32;
        let mut reply = String::new();
        let mut raw_tail = String::new();
        let mut usage = Value::Null;
        let mut model_used = None;
        let mut stop_reason = None;
        let mut tool_loop = ToolLoopMonitor::default();
        let mut text_loop = TextLoopMonitor::default();

        loop {
            if let Some(limit) = limit
                && turns >= limit
            {
                break;
            }
            let (completion, used, tool_stop) = self.complete_with_tools(
                catalog,
                messages.clone(),
                model,
                max_tokens,
                temperature,
                &mut tool_loop,
            )?;
            turns = turns.saturating_add(1);
            tool_calls = tool_calls.saturating_add(used);
            let text = completion.content.trim().to_owned();
            // 多轮只保留最后一轮的用量 / 模型：对调用方来说累计量意义不大，
            // 而每轮的上游模型一般相同。
            usage = completion.usage;
            model_used = completion.model;
            if !text.is_empty() {
                raw_tail = text.clone();
                let cleaned = strip_done(&text);
                if !cleaned.is_empty() {
                    reply = cleaned;
                }
            }
            // 工具监控已经判定停滞：这一轮已经不再下发工具，直接采用它的收口文本。
            if let Some(reason) = tool_stop {
                self.host
                    .warn(&format!("agent: {reason}，循环模式已自动收口"));
                stop_reason = Some(reason);
                break;
            }
            // 收敛：模型自己说完成了。
            if is_done(&text) {
                break;
            }
            // 没有 DONE 却连续复读同一段文本：判定停滞，保留最后一次输出。
            let signal = text_loop.observe(&text);
            if signal.tripped {
                let reason = format!("模型连续 {} 轮返回相同内容", signal.repeat);
                self.host.warn(&format!("agent: {reason}，已自动停止循环"));
                stop_reason = Some(reason);
                break;
            }
            // 没完成：把这一轮输出放回上下文，再推一句"继续"。
            messages.push(json!({ "role": "assistant", "content": text }));
            messages.push(json!({ "role": "user", "content": LOOP_NUDGE }));
        }

        if reply.is_empty() {
            // 模型全程只回 DONE（或空串）：把原文给用户，总比发空消息强。
            reply = raw_tail;
        }
        if reply.is_empty() {
            return Err(AgentError::Gateway(format!(
                "网关 {turns} 轮都没有返回文本"
            )));
        }
        Ok(TurnDraft {
            reply,
            turns,
            tool_calls,
            stop_reason,
            usage,
            model: model_used,
        })
    }

    /// 工具回合的流式兜底：同步跑完一轮（含工具循环），再把终稿按块喂给 `sink`。
    ///
    /// 效果与 worker 里「网关不支持 stream」时的回放一致；区别只是这里没有
    /// 「连接」可等，占位符在开始前就发。
    fn replay_stream(
        &self,
        store: &SessionStore,
        request: &TurnRequest,
        on_connected: &mut dyn FnMut(),
        sink: &mut dyn FnMut(&str) -> bool,
    ) -> AgentResult<StreamOutcome> {
        on_connected();
        let outcome = self.run(store, request, RunMode::Single, None)?;
        let mut reply = String::new();
        for chunk in crate::core::chunk_text(&outcome.reply, consts::STREAM_CHUNK_CHARS.max(1)) {
            reply.push_str(&chunk);
            if !sink(&chunk) {
                return Ok(StreamOutcome {
                    reply,
                    session: outcome.session,
                    cancelled: true,
                    error: None,
                    model: outcome.model,
                    usage: outcome.usage,
                });
            }
        }
        Ok(StreamOutcome {
            reply: outcome.reply,
            session: outcome.session,
            cancelled: false,
            error: None,
            model: outcome.model,
            usage: outcome.usage,
        })
    }
}

/// 解析任务定位：显式 session id 优先，否则用 chat + topic。
fn resolve_task_key(store: &SessionStore, request: &TaskRequest) -> AgentResult<ChatKey> {
    match request
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        Some(id) => match store.find(id)? {
            Some(session) => Ok(session.key()),
            None => Err(AgentError::BadRequest(format!("会话 {id} 不存在"))),
        },
        None => Ok(request.key),
    }
}

/// 任务模式的内置工具屏蔽：不允许模型递归调用 agent 自身，避免套娃。
fn task_denylist(config: &Config) -> Vec<String> {
    let mut deny = config.tool_denylist.clone();
    for name in [
        "fengyegf.agent.run",
        "fengyegf.agent.chat",
        "fengyegf.agent.session",
        "fengyegf.agent.task",
        "fengyegf.agent.control",
    ] {
        deny.push(name.to_owned());
    }
    deny
}

/// 预算检查；返回人类可读的停止原因。
fn task_budget_reason(task: &Task) -> Option<String> {
    if task.budget.max_steps > 0 && task.usage.steps >= task.budget.max_steps {
        return Some(format!("步数预算已用尽（{}）", task.budget.max_steps));
    }
    if task.budget.max_tool_calls > 0 && task.usage.tool_calls >= task.budget.max_tool_calls {
        return Some(format!(
            "工具调用预算已用尽（{}）",
            task.budget.max_tool_calls
        ));
    }
    if task.budget.max_seconds > 0
        && task.usage.elapsed_ms >= task.budget.max_seconds.saturating_mul(1_000)
    {
        return Some(format!("墙钟预算已用尽（{}s）", task.budget.max_seconds));
    }
    if task.budget.max_tokens > 0 && task.usage.total_tokens >= task.budget.max_tokens {
        return Some(format!("token 预算已用尽（{}）", task.budget.max_tokens));
    }
    None
}

/// 追加证据并去重。
fn append_evidence(seen: &mut Vec<String>, items: &[String]) {
    for item in items {
        let item = clip_text(item, 1_000);
        if item.is_empty() || seen.iter().any(|existing| existing == &item) {
            continue;
        }
        seen.push(item);
    }
}

/// 判断工具回填是不是失败（工具目录统一用 `{"ok":false,…}`）。
fn tool_output_failed(output: &str) -> bool {
    serde_json::from_str::<Value>(output)
        .ok()
        .and_then(|value| value.get("ok").and_then(Value::as_bool))
        .is_some_and(|ok| !ok)
}

/// 统一失败回填文本。
fn error_text(message: &str) -> String {
    json!({ "ok": false, "error": message }).to_string()
}

/// 按字符截断。
fn clip_text(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let out: String = chars.by_ref().take(max_chars.max(1)).collect();
    if chars.next().is_some() {
        format!("{out}…")
    } else {
        out
    }
}

/// 停滞收口后模型仍然不说话时，给用户一条可理解的最小兜底文本。
fn stop_fallback(reason: &str) -> String {
    format!("已自动停止工具循环：{reason}。请换一种方式或补充目标后再试。")
}

/// 放进上下文里的监控提示（模型下次请求能看到，避免继续重复同一个调用）。
fn monitor_notice(reason: &str) -> String {
    format!(
        "[Agent 监控] {reason}。本轮已停止继续下发和执行工具；不要重复刚才的调用，\
         请基于已有信息直接给出结论，或说明还缺少什么。"
    )
}

/// 按协议把监控提示放进上下文。
///
/// Anthropic 要求 user / assistant 交替，工具结果本身就是一条 user 消息；这里把
/// 提示作为 text 块**并入**那条消息，而不是再追加一条 user。另外两种协议直接追加
/// 一条 user 消息。
fn append_monitor_notice(messages: &mut Vec<Value>, protocol: ProtocolKind, notice: &str) {
    match protocol {
        ProtocolKind::AnthropicMessages => {
            let last_is_user = messages
                .last()
                .and_then(|message| message.get("role"))
                .and_then(Value::as_str)
                == Some("user");
            if last_is_user
                && let Some(blocks) = messages
                    .last_mut()
                    .and_then(|message| message.get_mut("content"))
                    .and_then(Value::as_array_mut)
            {
                blocks.push(json!({ "type": "text", "text": notice }));
                return;
            }
            messages.push(json!({
                "role": "user",
                "content": [{ "type": "text", "text": notice }]
            }));
        }
        ProtocolKind::OpenAiChat => {
            messages.push(json!({ "role": "user", "content": notice }));
        }
        ProtocolKind::OpenAiResponses => {
            messages.push(json!({
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": notice }]
            }));
        }
    }
}

/// 会话定位：`session_id` 优先，其次 `ChatKey`。
fn resolve_key(store: &SessionStore, request: &TurnRequest) -> AgentResult<ChatKey> {
    match request
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        Some(id) => match store.find(id)? {
            Some(session) => Ok(session.key()),
            None => Err(AgentError::BadRequest(format!("会话 {id} 不存在"))),
        },
        None => Ok(request.key),
    }
}

/// 会话标题：首条用户消息压平空白后取前 `TITLE_CHARS` 个字符。
fn session_title(user_text: &str) -> String {
    // 引用块不是用户说的话，标题从用户原话开始取。
    let plain = crate::core::strip_quote_block(user_text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let title: String = plain.chars().take(TITLE_CHARS).collect();
    let title = title.trim();
    if title.is_empty() {
        "AI 会话".to_owned()
    } else {
        title.to_owned()
    }
}

/// 下发的模型：入参 → 配置 → 都不给就交给网关默认（返回 `None`）。
fn configured_model(requested: Option<&str>, config: &Config) -> Option<String> {
    requested
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            let model = config.model.trim();
            if model.is_empty() {
                None
            } else {
                Some(model.to_owned())
            }
        })
}

/// 空文本完成：错误里带上结束原因，便于区分"被长度截断"和"模型什么都没说"。
fn empty_completion(completion: &Completion) -> AgentError {
    AgentError::Gateway(format!(
        "网关返回空文本（finish_reason={}）",
        completion.finish_reason.as_deref().unwrap_or("未知")
    ))
}

/// 是否值得重试：参数错误、配置错误重试也没用，直接失败。
fn retryable(error: &AgentError) -> bool {
    !matches!(error, AgentError::BadRequest(_)) && !error.to_string().contains("配置错误")
}

/// 文本末尾是否有 DONE 收敛标记（大小写不敏感，且要求词边界）。
fn is_done(text: &str) -> bool {
    let trimmed = text.trim();
    let upper = trimmed.to_ascii_uppercase();
    if upper == DONE_MARKER {
        return true;
    }
    if !upper.ends_with(DONE_MARKER) {
        return false;
    }
    // `UNDONE` 这种不算：DONE 前面必须是空白 / 标点。
    let head = &upper[..upper.len() - DONE_MARKER.len()];
    head.chars()
        .next_back()
        .is_some_and(|last| !last.is_ascii_alphanumeric())
}

/// 去掉末尾的 DONE 标记以及紧跟的句末标点。
fn strip_done(text: &str) -> String {
    let trimmed = text.trim();
    // 先去掉尾部标点，再判断 DONE：模型经常写成「结论 DONE。」
    let without_punct = trimmed.trim_end_matches(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '。' | '.' | '！' | '!' | '？' | '?' | '，' | ',' | '；' | ';'
            )
    });
    if !is_done(without_punct) {
        return trimmed.to_owned();
    }
    let cut = without_punct.len() - DONE_MARKER.len();
    if cut == 0 {
        return String::new();
    }
    without_punct[..cut]
        .trim_end_matches(|c: char| {
            c.is_whitespace()
                || matches!(
                    c,
                    '。' | '.' | '！' | '!' | '？' | '?' | '，' | ',' | '；' | ';'
                )
        })
        .trim()
        .to_owned()
}

#[cfg(test)]
mod task_runtime_tests {
    use super::*;
    use crate::agent::{ArtifactStore, Registry, TaskBudget};
    use fuyubot_plugin_api::{
        ABI_VERSION, EventCallbackFn, HostApiVTable, MiddlewareCallbackFn, MiddlewareHandle,
        RequestId, ServiceHandle, ServiceVTable, SubscriptionHandle, ToolHandle, ToolHandlerFn,
        WaitHandle,
    };
    use std::collections::VecDeque;
    use std::ffi::{CStr, CString, c_char, c_void};
    use std::sync::{Mutex, MutexGuard};

    static SCRIPT: Mutex<VecDeque<Value>> = Mutex::new(VecDeque::new());
    static TOOL_CALLS: Mutex<Vec<String>> = Mutex::new(Vec::new());
    static SERVICE_CALLS: Mutex<Vec<String>> = Mutex::new(Vec::new());
    static TEST_RUN_LOCK: Mutex<()> = Mutex::new(());

    fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
        value.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    fn leak(value: &Value) -> *const c_char {
        CString::new(value.to_string())
            .map(|text| text.into_raw() as *const c_char)
            .unwrap_or(std::ptr::null())
    }

    unsafe extern "C" fn on(
        _host: *mut c_void,
        _event: *const c_char,
        _filter: *const c_char,
        _cb: Option<EventCallbackFn>,
        _ud: *mut c_void,
    ) -> SubscriptionHandle {
        SubscriptionHandle { id: 1 }
    }
    unsafe extern "C" fn off(_host: *mut c_void, _handle: SubscriptionHandle) {}
    unsafe extern "C" fn log(_host: *mut c_void, _level: u32, _message: *const c_char) {}
    unsafe extern "C" fn emit(
        _host: *mut c_void,
        _event: *const c_char,
        _payload: *const c_char,
    ) -> i32 {
        0
    }
    unsafe extern "C" fn register_tool(
        _host: *mut c_void,
        _descriptor: *const c_char,
        _handler: Option<ToolHandlerFn>,
        _user: *mut c_void,
    ) -> ToolHandle {
        ToolHandle::INVALID
    }
    unsafe extern "C" fn call_tool(
        _host: *mut c_void,
        _name: *const c_char,
        _input: *const c_char,
    ) -> RequestId {
        RequestId::INVALID
    }
    unsafe extern "C" fn call_tool_result(
        _host: *mut c_void,
        name: *const c_char,
        input: *const c_char,
    ) -> *const c_char {
        let name = unsafe { CStr::from_ptr(name) }.to_string_lossy();
        let input = unsafe { CStr::from_ptr(input) }.to_string_lossy();
        lock(&TOOL_CALLS).push(format!("{}:{}", name, input));
        leak(&json!({ "ok": true, "echo": "ok" }))
    }
    unsafe extern "C" fn list_tools(_host: *mut c_void) -> *const c_char {
        leak(&json!([
            {
                "name": "test.echo",
                "description": "测试用 echo 工具",
                "input_schema": { "type": "object", "properties": {} }
            }
        ]))
    }
    unsafe extern "C" fn list_plugins(_host: *mut c_void) -> *const c_char {
        std::ptr::null()
    }
    unsafe extern "C" fn provide(
        _host: *mut c_void,
        _name: *const c_char,
        _vtable: *const ServiceVTable,
    ) -> ServiceHandle {
        ServiceHandle::INVALID
    }
    unsafe extern "C" fn get(_host: *mut c_void, _name: *const c_char) -> *const ServiceVTable {
        std::ptr::null()
    }
    unsafe extern "C" fn td(_host: *mut c_void, _method: *const c_char) -> RequestId {
        RequestId::INVALID
    }
    unsafe extern "C" fn td2(
        _host: *mut c_void,
        _name: *const c_char,
        _payload: *const c_char,
    ) -> RequestId {
        RequestId { id: 42 }
    }
    unsafe extern "C" fn middleware(
        _host: *mut c_void,
        _stage: u32,
        _cb: Option<MiddlewareCallbackFn>,
        _user: *mut c_void,
    ) -> MiddlewareHandle {
        MiddlewareHandle::INVALID
    }
    unsafe extern "C" fn wait(
        _host: *mut c_void,
        _filter: *const c_char,
        _timeout: u64,
    ) -> WaitHandle {
        WaitHandle::INVALID
    }
    unsafe extern "C" fn cancel(_host: *mut c_void, _handle: WaitHandle) {}
    unsafe extern "C" fn simplify(_host: *mut c_void, _op: *const c_char) -> RequestId {
        RequestId::INVALID
    }
    unsafe extern "C" fn simplify_result(_host: *mut c_void, _op: *const c_char) -> *const c_char {
        leak(&json!({ "ok": true }))
    }
    unsafe extern "C" fn execute(_host: *mut c_void, _request: *const c_char) -> *const c_char {
        std::ptr::null()
    }
    unsafe extern "C" fn get_config(
        _host: *mut c_void,
        _section: *const c_char,
        _key: *const c_char,
    ) -> *const c_char {
        std::ptr::null()
    }
    unsafe extern "C" fn set_config(
        _host: *mut c_void,
        _key: *const c_char,
        _value: *const c_char,
    ) -> i32 {
        0
    }
    unsafe extern "C" fn current_plugin(_host: *mut c_void) -> *const c_char {
        CString::new("test")
            .map(|text| text.into_raw() as *const c_char)
            .unwrap_or(std::ptr::null())
    }
    unsafe extern "C" fn call_service(
        _host: *mut c_void,
        service: *const c_char,
        method: *const c_char,
        _input: *const c_char,
    ) -> *const c_char {
        let service = unsafe { CStr::from_ptr(service) }.to_string_lossy();
        let method = unsafe { CStr::from_ptr(method) }.to_string_lossy();
        lock(&SERVICE_CALLS).push(format!("{}.{}", service, method));
        if service != "fengyegf.llm" {
            return leak(&json!({ "ok": false, "message": "unknown service" }));
        }
        match method.as_ref() {
            "describe" => leak(&json!({ "default_model": "fake" })),
            "models" => leak(&json!({
                "ok": true,
                "models": [{
                    "id": "fake",
                    "name": "Fake",
                    "context_window": 100000,
                    "max_output_tokens": 4096
                }]
            })),
            "chat" => {
                let reply = lock(&SCRIPT)
                    .pop_front()
                    .unwrap_or_else(|| json!({ "ok": false, "message": "script exhausted" }));
                leak(&reply)
            }
            _ => leak(&json!({ "ok": false, "message": "unsupported method" })),
        }
    }
    unsafe extern "C" fn last_error(_host: *mut c_void) -> *const c_char {
        std::ptr::null()
    }
    unsafe extern "C" fn list_services(_host: *mut c_void) -> *const c_char {
        leak(&json!([{
            "name": "fengyegf.llm",
            "methods": ["chat", "models", "describe"]
        }]))
    }
    unsafe extern "C" fn set_config_section(
        _host: *mut c_void,
        _section: *const c_char,
        _key: *const c_char,
        _value: *const c_char,
    ) -> i32 {
        -1
    }

    fn host() -> HostApi {
        let vtable: &'static HostApiVTable = Box::leak(Box::new(HostApiVTable {
            version: ABI_VERSION,
            size: core::mem::size_of::<HostApiVTable>() as u32,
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
            td_invoke: Some(td),
            td_invoke_simplified: Some(td2),
            td_execute: Some(execute),
            use_middleware: Some(middleware),
            wait_for_update: Some(wait),
            cancel_wait: Some(cancel),
            log: Some(log),
            get_config: Some(get_config),
            set_config: Some(set_config),
            provide_service_shared: Some(provide),
            simplify_invoke: Some(simplify),
            simplify_invoke_result: Some(simplify_result),
            current_plugin: Some(current_plugin),
            call_service: Some(call_service),
            last_error: Some(last_error),
            list_services: Some(list_services),
            set_config_section: Some(set_config_section),
        }));
        unsafe { HostApi::from_raw(vtable) }.expect("fake host")
    }

    fn tool_call(id: &str, name: &str, arguments: Value) -> Value {
        json!({
            "id": id,
            "type": "function",
            "function": { "name": name, "arguments": arguments.to_string() }
        })
    }

    fn completion(content: &str, tool_calls: Vec<Value>, finish: &str) -> Value {
        json!({
            "ok": true,
            "protocol": "openai-chat",
            "data": {
                "choices": [{
                    "message": {
                        "content": content,
                        "tool_calls": tool_calls
                    },
                    "finish_reason": finish
                }],
                "model": "fake",
                "usage": { "prompt_tokens": 10, "completion_tokens": 5 }
            }
        })
    }

    #[test]
    fn task_runtime_executes_tool_and_verifier() {
        let _guard = lock(&TEST_RUN_LOCK);
        let dir = std::env::current_dir().unwrap().join(".tmp").join(format!(
            "agent-task-runtime-{}-{}",
            std::process::id(),
            crate::unix_now()
        ));
        let config = Config {
            session_dir: dir.join("sessions").display().to_string(),
            task_dir: dir.join("tasks").display().to_string(),
            model: "fake".to_owned(),
            ..Config::default()
        };
        std::fs::create_dir_all(dir.join("models")).unwrap();
        std::fs::write(
            config.models_cache_path(),
            json!({
                "version": 1,
                "source": "https://openrouter.ai/api/v1/models",
                "updated_at": 0,
                "models": [{
                    "id": "fake",
                    "name": "Fake",
                    "context_window": 100000,
                    "max_output_tokens": 4096
                }],
                "raw": null
            })
            .to_string(),
        )
        .unwrap();

        let sessions = SessionStore::open(&config).unwrap();
        let tasks = Arc::new(TaskStore::open(&config).unwrap());
        let engine = AgentEngine::new(
            host(),
            Arc::new(config),
            Arc::new(Registry::new()),
            Arc::new(ArtifactStore::new()),
            Arc::clone(&tasks),
        );

        lock(&SCRIPT).clear();
        lock(&TOOL_CALLS).clear();
        lock(&SERVICE_CALLS).clear();
        let mut script = lock(&SCRIPT);
        script.push_back(completion(
            "",
            vec![
                tool_call("c1", "test.echo", json!({ "x": "one" })),
                tool_call(
                    "c2",
                    CONTROL_TOOL,
                    json!({
                        "status": "continue",
                        "progress": "已调用 echo",
                        "plan": [{ "title": "echo", "status": "done" }]
                    }),
                ),
            ],
            "tool_calls",
        ));
        script.push_back(completion(
            "",
            vec![tool_call(
                "c3",
                CONTROL_TOOL,
                json!({
                    "status": "done",
                    "progress": "完成",
                    "reply": "任务完成",
                    "evidence": ["test.echo 返回 ok"]
                }),
            )],
            "tool_calls",
        ));
        script.push_back(completion(
            "{\"complete\":true,\"missing\":[],\"reason\":\"目标与证据一致\"}",
            Vec::new(),
            "stop",
        ));
        drop(script);

        let outcome = engine
            .run_task(
                &sessions,
                TaskRequest {
                    key: ChatKey::new(42, None),
                    session_id: None,
                    goal: "调用 echo 并确认结果".to_owned(),
                    acceptance: "echo 返回 ok".to_owned(),
                    origin_message_id: None,
                    system_prompt: None,
                    model: Some("fake".to_owned()),
                    max_tokens: None,
                    budget: TaskBudget::default(),
                    resume: None,
                    user_input: None,
                },
            )
            .unwrap();

        assert_eq!(outcome.task.status, TaskStatus::Completed);
        assert_eq!(outcome.reply, "任务完成");
        assert_eq!(outcome.task.usage.steps, 2);
        assert_eq!(outcome.task.usage.tool_calls, 1);
        assert_eq!(outcome.task.usage.verification_calls, 1);
        assert!(
            outcome
                .task
                .evidence
                .iter()
                .any(|item| item.contains("echo"))
        );

        let trace = tasks.trace_tail(&outcome.task.id, 50).unwrap();
        assert!(trace.iter().any(|event| event.kind == TraceKind::ToolCall));
        assert!(
            trace
                .iter()
                .any(|event| event.kind == TraceKind::Verification)
        );
        let session = sessions
            .load(&ChatKey::new(42, None))
            .unwrap()
            .expect("session");
        assert_eq!(session.messages.len(), 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn task_runtime_waits_for_user_and_resumes() {
        let _guard = lock(&TEST_RUN_LOCK);
        let dir = std::env::current_dir().unwrap().join(".tmp").join(format!(
            "agent-task-resume-{}-{}",
            std::process::id(),
            crate::unix_now()
        ));
        let config = Config {
            session_dir: dir.join("sessions").display().to_string(),
            task_dir: dir.join("tasks").display().to_string(),
            model: "fake".to_owned(),
            ..Config::default()
        };
        std::fs::create_dir_all(dir.join("models")).unwrap();
        std::fs::write(
            config.models_cache_path(),
            json!({
                "version": 1,
                "source": "https://openrouter.ai/api/v1/models",
                "updated_at": 0,
                "models": [{
                    "id": "fake",
                    "name": "Fake",
                    "context_window": 100000,
                    "max_output_tokens": 4096
                }],
                "raw": null
            })
            .to_string(),
        )
        .unwrap();

        let sessions = SessionStore::open(&config).unwrap();
        let tasks = Arc::new(TaskStore::open(&config).unwrap());
        let engine = AgentEngine::new(
            host(),
            Arc::new(config),
            Arc::new(Registry::new()),
            Arc::new(ArtifactStore::new()),
            Arc::clone(&tasks),
        );

        lock(&SCRIPT).clear();
        let mut script = lock(&SCRIPT);
        script.push_back(completion(
            "",
            vec![tool_call(
                "c1",
                CONTROL_TOOL,
                json!({
                    "status": "need_user",
                    "progress": "等待确认",
                    "reply": "确认发送到话题 7 吗？"
                }),
            )],
            "tool_calls",
        ));
        script.push_back(completion(
            "",
            vec![tool_call(
                "c2",
                CONTROL_TOOL,
                json!({
                    "status": "done",
                    "progress": "用户已确认，完成",
                    "reply": "已按确认完成",
                    "evidence": ["用户回答：确认"]
                }),
            )],
            "tool_calls",
        ));
        script.push_back(completion(
            "{\"complete\":true,\"missing\":[],\"reason\":\"用户已确认\"}",
            Vec::new(),
            "stop",
        ));
        drop(script);

        let first = engine
            .run_task(
                &sessions,
                TaskRequest {
                    key: ChatKey::new(43, Some(7)),
                    session_id: None,
                    goal: "发送到话题 7".to_owned(),
                    acceptance: "用户确认后发送".to_owned(),
                    origin_message_id: None,
                    system_prompt: None,
                    model: Some("fake".to_owned()),
                    max_tokens: None,
                    budget: TaskBudget::default(),
                    resume: None,
                    user_input: None,
                },
            )
            .unwrap();
        assert_eq!(first.task.status, TaskStatus::WaitingUser);
        assert_eq!(first.reply, "确认发送到话题 7 吗？");

        let second = engine
            .run_task(
                &sessions,
                TaskRequest {
                    key: ChatKey::new(43, Some(7)),
                    session_id: None,
                    goal: String::new(),
                    acceptance: String::new(),
                    origin_message_id: None,
                    system_prompt: None,
                    model: Some("fake".to_owned()),
                    max_tokens: None,
                    budget: TaskBudget::default(),
                    resume: Some(first.task.id.clone()),
                    user_input: Some("确认".to_owned()),
                },
            )
            .unwrap();
        assert_eq!(second.task.status, TaskStatus::Completed);
        assert_eq!(second.reply, "已按确认完成");
        assert_eq!(second.task.usage.steps, 2);
        assert_eq!(second.task.usage.verification_calls, 1);

        let session = sessions
            .load(&ChatKey::new(43, Some(7)))
            .unwrap()
            .expect("session");
        assert_eq!(session.messages.len(), 4);
        assert_eq!(session.messages[2].content, "确认");
        let _ = std::fs::remove_dir_all(dir);
    }
}
