//! `GET /models` 的数据结构。
//!
//! 字段按 DeepSeek `listModels` 文档建模；未知字段一律收进 `extra`，因此同一套
//! 解析器也能读取经典 OpenAI 模型对象（只有 `id` / `object` / `owned_by` / `created`）。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

fn default_list_object() -> String {
    "list".to_owned()
}

fn default_model_object() -> String {
    "model".to_owned()
}

/// `GET /models` 的顶层响应。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelList {
    /// 对象的类型；文档固定为 `list`。
    #[serde(default = "default_list_object")]
    pub object: String,
    /// 模型对象列表。
    #[serde(default)]
    pub data: Vec<ModelInfo>,
    /// 顶层未建模字段（例如某些兼容网关的 `total`）。
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// 单个模型及其能力 / 限制元数据。
///
/// `name` / `context_window` / `max_output_tokens` / 模态 / `effort` / `api_capabilities`
/// 在文档里都是可选项：上游没有定义时保持 `None`，不臆造数值。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelInfo {
    /// 模型标识符，用于请求里的 `model` 字段。
    pub id: String,
    /// 对象类型；文档固定为 `model`。
    #[serde(default = "default_model_object")]
    pub object: String,
    /// 拥有该模型的组织。
    #[serde(default)]
    pub owned_by: String,
    /// 展示名称，供模型选择器 / 模型发现工具使用。
    #[serde(default)]
    pub name: Option<String>,
    /// 上下文窗口 token 总容量（输入 + 输出）。
    #[serde(default)]
    pub context_window: Option<u64>,
    /// 单次响应输出 token 上限（即 `max_tokens` 可接受的最大值）。
    #[serde(default)]
    pub max_output_tokens: Option<u64>,
    /// 接受的输入模态：`text` / `image`。
    #[serde(default)]
    pub input_modalities: Option<Vec<String>>,
    /// 可生成的输出模态：`text`。
    #[serde(default)]
    pub output_modalities: Option<Vec<String>>,
    /// 思考模式下的推理强度档位。
    #[serde(default)]
    pub effort: Option<Effort>,
    /// 按 API 协议声明的模型行为。
    #[serde(default)]
    pub api_capabilities: Option<ApiCapabilities>,
    /// 未建模字段（例如 OpenAI 的 `created`）。
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// 开启思考模式时可用的推理强度（effort）档位。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Effort {
    /// `reasoning_effort` 可接受的档位，按建议展示顺序排列；不包含关闭思考的 `none`。
    #[serde(default)]
    pub supported_levels: Vec<String>,
    /// 未显式指定推理强度时的服务端默认档位。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_level: Option<String>,
    /// 未建模字段。
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// 按 API 协议声明的能力。
///
/// 已知协议是 `anthropic_messages`；其他协议 / 厂商字段保留在 `extra`。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiCapabilities {
    /// Anthropic Messages API 下的模型行为。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anthropic_messages: Option<AnthropicMessagesCapabilities>,
    /// 未建模的协议能力。
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// Anthropic Messages API 下与多轮对话相关的声明。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnthropicMessagesCapabilities {
    /// `leading-only` 或 `in-history`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt_update: Option<String>,
    /// `leading-only` 或 `addition-only`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_update: Option<String>,
    /// 未建模字段。
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl ModelInfo {
    /// 保证展示名可用：上游没给 `name` 时回退到 `id`。
    pub fn normalize(&mut self) {
        let has_name = self
            .name
            .as_deref()
            .map(str::trim)
            .is_some_and(|name| !name.is_empty());
        if !has_name {
            self.name = Some(self.id.clone());
        }
        if self.object.trim().is_empty() {
            self.object = default_model_object();
        }
    }

    /// 展示名（`name` 优先，缺失时用 `id`）。
    pub fn display_name(&self) -> &str {
        self.name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(&self.id)
    }
}

impl ModelList {
    /// 按 id 查找模型。
    pub fn get(&self, id: &str) -> Option<&ModelInfo> {
        self.data.iter().find(|model| model.id == id)
    }
}
