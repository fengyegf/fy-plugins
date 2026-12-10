//! 工具 / 多轮推理的死循环监控。
//!
//! Agent 不再按「最多调用几轮工具」「最多循环几轮」封顶——真自主应当由模型自己
//! 决定什么时候结束。这里只盯一种失败形态：**同一个工具持续返回同一个结果**。
//!
//! 两条判定同时生效：
//!
//! 1. 完全相同的调用（工具名 + 规范化入参）连续返回完全相同的文本；
//! 2. 同一个工具（即使入参变了）连续返回完全相同的文本。
//!
//! 任一判定连续命中 [`REPEAT_LIMIT`] 次，就认为这一轮已经停滞：停止继续执行工具，
//! 在上下文里放一条提示，并让模型在不带工具的情况下收口。
//!
//! 多轮循环模式另有一条纯文本监控：模型连续多轮原样复读同一段回答，也视为停滞。
//! 这些都是纯内存状态机，不碰宿主 / 网络。

use serde_json::Value;

/// 连续重复多少次后判定为停滞。
///
/// 6 次足够过滤「换参数试探 / 重试几次」的正常行为，又能在死循环真正烧额度前停住。
pub const REPEAT_LIMIT: usize = 6;

/// 一次观测结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RepeatSignal {
    /// 当前最长连续重复次数。
    pub repeat: usize,
    /// 是否已经达到阈值。
    pub tripped: bool,
}

impl RepeatSignal {
    fn new(repeat: usize) -> Self {
        Self {
            repeat,
            tripped: repeat >= REPEAT_LIMIT,
        }
    }
}

/// 连续相同值的计数器。
#[derive(Debug, Clone, Default)]
struct Streak {
    value: String,
    count: usize,
}

impl Streak {
    fn observe(&mut self, value: String) -> usize {
        if !self.value.is_empty() && self.value == value {
            self.count = self.count.saturating_add(1);
        } else {
            self.value = value;
            self.count = 1;
        }
        self.count
    }
}

/// 工具调用死循环监控。
#[derive(Debug, Clone, Default)]
pub struct ToolLoopMonitor {
    /// 工具名 + 规范化入参 + 结果。
    exact: Streak,
    /// 工具名 + 结果（不要求入参相同）。
    same_tool: Streak,
}

impl ToolLoopMonitor {
    /// 记录一次已执行的工具调用。
    pub fn observe(&mut self, name: &str, arguments: &str, output: &str) -> RepeatSignal {
        let arguments = canonical_arguments(arguments);
        let output = canonical_output(output);
        let exact = self
            .exact
            .observe(format!("{name}\u{1f}{arguments}\u{1f}{output}"));
        let same_tool = self.same_tool.observe(format!("{name}\u{1f}{output}"));
        RepeatSignal::new(exact.max(same_tool))
    }
}

/// 多轮循环模式的文本复读监控。
#[derive(Debug, Clone, Default)]
pub struct TextLoopMonitor {
    text: Streak,
}

impl TextLoopMonitor {
    /// 记录一轮助手输出；空输出也算一种稳定的「没有进展」。
    pub fn observe(&mut self, text: &str) -> RepeatSignal {
        let text = text.trim();
        let fingerprint = if text.is_empty() {
            "<empty>".to_owned()
        } else {
            text.to_owned()
        };
        RepeatSignal::new(self.text.observe(fingerprint))
    }
}

/// 入参规范化：合法 JSON 统一序列化（对象键顺序稳定），非 JSON 原样按去空白文本比较。
fn canonical_arguments(raw: &str) -> String {
    let text = raw.trim();
    if text.is_empty() {
        return "{}".to_owned();
    }
    match serde_json::from_str::<Value>(text) {
        Ok(value) => value.to_string(),
        Err(_) => text.to_owned(),
    }
}

/// 结果规范化：长结果每次都会拿一个新的随机 artifact id，但内容其实可能是同一份。
/// 比较前把 envelope 里的 id（以及提示文案里的同一 id）替换成固定占位，避免把
/// 「同样的长结果」误判成不同的结果。
fn canonical_output(raw: &str) -> String {
    let Ok(Value::Object(mut map)) = serde_json::from_str::<Value>(raw) else {
        return raw.to_owned();
    };
    let Some(id) = map
        .get("artifact")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
    else {
        return raw.to_owned();
    };
    map.insert(
        "artifact".to_owned(),
        Value::String("<artifact>".to_owned()),
    );
    Value::Object(map).to_string().replace(&id, "<artifact>")
}
