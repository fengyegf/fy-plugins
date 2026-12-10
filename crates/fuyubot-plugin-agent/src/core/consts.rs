//! 内置常量：平台契约与安全边界。
//!
//! Agent 的自主节奏不再由「工具最多几轮」「循环最多几轮」这类轮数上限决定：
//! 模型可以一直调用工具 / 迭代，直到自己收敛；只有真正停滞（同一个工具持续返回
//! 同一个结果、或模型连续复读同一段文本）时，`agent::loopwatch` 才会自动收口。
//!
//! 这里只保留 Telegram 限制、上下文 / 落盘的安全边界、流式与超时这些
//! 「换了部署环境也不会想改」的技术常量。

/// 网关方法默认值（`chat` / `messages` / `responses`）。
pub const DEFAULT_GATEWAY_METHOD: &str = "chat";

/// 长结果缓存时长（秒）：过期后模型再读会得到「不存在或已过期」。
pub const ARTIFACT_TTL_SECS: u64 = 600;
/// 内存里最多缓存多少个长结果。
pub const ARTIFACT_MAX_ENTRIES: usize = 64;
/// 长结果缓存总字节上限（UTF-8）。
pub const ARTIFACT_MAX_BYTES: usize = 16 * 1024 * 1024;
/// 单个长结果的字节上限；超过就不缓存，退回普通截断。
pub const ARTIFACT_MAX_ITEM_BYTES: usize = 2 * 1024 * 1024;
/// 读取工具显式 `limit` 的上限；不传 `limit` 时按 artifact 记录 / 模型预算的页长。
pub const ARTIFACT_READ_MAX_CHARS: usize = 3_500;
/// 字段过滤默认返回多少个值。
pub const ARTIFACT_VALUE_DEFAULT_LIMIT: usize = 200;
/// 字段过滤一次最多返回多少个值。
pub const ARTIFACT_VALUE_MAX_LIMIT: usize = 1_000;
/// 单个过滤值的字符上限（超长字符串会截断）。
pub const ARTIFACT_VALUE_MAX_CHARS: usize = 500;

/// 分块回放时每块的基础字符数。
pub const STREAM_CHUNK_CHARS: usize = 30;
/// 同一会话连续消息的合并窗口（毫秒）：窗口内到达的消息合成一次请求，只回答最后一条。
///
/// 用户连发几句时，不要每句都请求一次模型；等一小段静默再一起送进去，
/// 既省额度也避免「一句话一条回复」的刷屏。命令不参与合并。
pub const MESSAGE_MERGE_MS: u64 = 600;
/// 一轮最多合并的消息条数（防止刷屏把窗口无限延长）。
pub const MESSAGE_MERGE_MAX: usize = 20;
/// 草稿更新间隔（毫秒）。
pub const STREAM_INTERVAL_MS: u64 = 200;
/// 分块回放的总时长上限（秒）：超过就自动放大块、快速补完。
pub const STREAM_MAX_SECONDS: u64 = 6;
/// 网关真流式的总超时（毫秒）。
pub const STREAM_TIMEOUT_MS: u64 = 120_000;
/// 两次增量之间最多等多久（毫秒）；超时视为模型卡住。
pub const STREAM_IDLE_TIMEOUT_MS: u64 = 30_000;
/// 网关流轮询间隔（毫秒）。
pub const STREAM_POLL_MS: u64 = 50;
/// 是否给草稿挂「停止生成」按钮。
pub const STREAM_CAN_STOP: bool = true;
/// 富草稿里思考块（`inputPageBlockThinking`）的文案。
pub const THINKING_TEXT: &str = "Thinking…";

/// TDLib 发送 / 编辑等应答超时（毫秒）。
pub const SEND_TIMEOUT_MS: u64 = 30_000;
/// TDLib 话题 / 身份等辅助调用超时（毫秒）。
pub const ACTION_TIMEOUT_MS: u64 = 15_000;

/// 单条回复字符上限（Telegram 单条 4096，留余量）。
pub const MAX_REPLY_CHARS: usize = 3_500;
/// 引用正文 / 用户选中片段的字符上限。
pub const QUOTE_MAX_CHARS: usize = 800;

/// 话题标题长度上限。
pub const TOPIC_TITLE_MAX_CHARS: usize = 24;
/// 话题图标颜色（Telegram 只认这六个值之一）。
pub const TOPIC_ICON_COLOR: i64 = 7_321_584;

/// 同一条消息的去重窗口（秒）。
pub const DEDUPE_WINDOW_SECS: u64 = 30;
/// 单个会话里 bot 之间最多连续往返轮数。
pub const BOT_MAX_DEPTH: u32 = 2;
/// 同一对端 bot 的最小回复间隔（秒）。
pub const BOT_RATE_LIMIT_SECS: u64 = 5;

/// 首次失败后的重试次数（0 = 不重试；总共尝试 `RETRY_TIMES + 1` 次）。
pub const RETRY_TIMES: u32 = 2;
/// 两次重试之间的等待（毫秒）。
pub const RETRY_DELAY_MS: u64 = 800;

/// 单会话保留的消息条数上限：只是落盘体积的最后一道闸，超出从最旧的丢。
/// 想长期记住更早的内容用 `/agent compress`。
pub const SESSION_MAX_MESSAGES: usize = 2_000;
/// 会话文件数上限（修剪用）。
pub const SESSION_MAX_SESSIONS: usize = 500;

/// 任务模式默认最多推进多少步。
pub const TASK_MAX_STEPS: u32 = 32;
/// 任务模式默认最多执行多少个工具调用。
pub const TASK_MAX_TOOL_CALLS: u32 = 96;
/// 任务模式默认最长墙钟时间（秒）。
pub const TASK_MAX_SECONDS: u64 = 900;
/// 任务模式默认 token 预算（0 = 不按 token 收口）。
pub const TASK_MAX_TOKENS: u64 = 400_000;
/// 连续失败多少次后终止任务。
pub const TASK_MAX_CONSECUTIVE_FAILURES: u32 = 4;
/// 任务上下文里每次带多少条最近轨迹。
pub const TASK_CONTEXT_TRACE_EVENTS: usize = 20;
/// 任务上下文 / 校验器输入的字符预算。
pub const TASK_CONTEXT_MAX_CHARS: usize = 24_000;
/// 任务终态保留天数（0 = 永久）。
pub const TASK_TTL_DAYS: u64 = 30;

/// 压缩请求的 temperature（总结要稳，不要发散）。
pub const COMPACT_TEMPERATURE: f64 = 0.3;
