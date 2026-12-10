//! 模型发现：调用 `GET /models`，解析模型元数据并组装稳定的工具输出。
//!
//! 这一层只依赖 [`crate::core::Transport`]，不参与协议请求构造：
//! - [`fetch`] 发请求并同时保留上游原始 JSON；
//! - [`ModelList::from_value`] 兼容 DeepSeek 元数据格式与经典 OpenAI 列表；
//! - [`ModelsResponse::into_value`] 输出 `models`（解析后元数据）与 `data`（原始响应），
//!   供 `fengyegf.llm.models` 工具 / 服务直接返回。

mod types;

use std::collections::BTreeMap;

use serde_json::{Value, json};

pub use types::{AnthropicMessagesCapabilities, ApiCapabilities, Effort, ModelInfo, ModelList};

use crate::core::{AuthMode, LlmError, LlmResult, Transport};

/// `GET /models` 的一次完整结果：原始响应 + 解析后的模型列表。
#[derive(Debug, Clone)]
pub struct ModelsResponse {
    /// 上游原始 JSON，保持原样透传。
    pub raw: Value,
    /// 解析并归一化后的模型列表。
    pub list: ModelList,
}

impl ModelsResponse {
    /// 组装工具 / 服务出参。
    ///
    /// - `filter` 为模型 id 时只返回该模型；找不到会返回错误，而不是静默空列表。
    /// - `include_raw` 为 true 时附上上游原始响应（`data`）。
    pub fn into_value(self, filter: Option<&str>, include_raw: bool) -> LlmResult<Value> {
        let Self { raw, list } = self;
        let filter = filter.map(str::trim).filter(|id| !id.is_empty());

        let models: Vec<&ModelInfo> = match filter {
            Some(id) => {
                let model = list.get(id).ok_or_else(|| {
                    LlmError::Other(format!(
                        "模型列表中没有 id={id} 的模型（可用：{}）",
                        available_ids(&list)
                    ))
                })?;
                vec![model]
            }
            None => list.data.iter().collect(),
        };

        let count = models.len();
        let models = serde_json::to_value(models)
            .map_err(|error| LlmError::Json(format!("模型列表序列化失败：{error}")))?;

        let mut value = json!({
            "ok": true,
            "object": list.object,
            "count": count,
            "models": models,
        });
        if include_raw {
            value["data"] = raw;
        }
        Ok(value)
    }
}

/// 发 `GET /models`，返回原始响应与解析结果。
pub fn fetch(transport: &Transport, path: &str) -> LlmResult<ModelsResponse> {
    let raw = transport.request_json("GET", path, AuthMode::Bearer, None)?;
    let list = ModelList::from_value(&raw)?;
    Ok(ModelsResponse { raw, list })
}

impl ModelList {
    /// 从任意上游 `/models` 响应解析。
    ///
    /// 接受三种形状：
    /// - 标准对象：`{"object":"list","data":[…], …}`
    /// - 少数网关：`{"models":[…]}`（`models` 当作 `data`）
    /// - 裸数组：`[{"id":"…"}, …]`
    pub fn from_value(value: &Value) -> LlmResult<Self> {
        let (object, entries, extra) = match value {
            Value::Object(map) => {
                let entries = map
                    .get("data")
                    .or_else(|| map.get("models"))
                    .and_then(Value::as_array)
                    .ok_or_else(|| {
                        LlmError::Json(
                            "模型列表响应缺少 data 数组（期望 {\"object\":\"list\",\"data\":[…]}）"
                                .to_owned(),
                        )
                    })?;
                let object = map
                    .get("object")
                    .and_then(Value::as_str)
                    .unwrap_or("list")
                    .to_owned();
                let extra = map
                    .iter()
                    .filter(|(key, _)| !matches!(key.as_str(), "object" | "data" | "models"))
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect::<BTreeMap<_, _>>();
                (object, entries, extra)
            }
            Value::Array(entries) => ("list".to_owned(), entries, BTreeMap::new()),
            _ => {
                return Err(LlmError::Json(format!(
                    "模型列表响应必须是对象或数组，实际是 {}",
                    json_type(value)
                )));
            }
        };

        let mut data = Vec::with_capacity(entries.len());
        for (index, entry) in entries.iter().enumerate() {
            let mut model =
                serde_json::from_value::<ModelInfo>(entry.clone()).map_err(|error| {
                    LlmError::Json(format!(
                        "模型列表第 {} 项不合法（id={}）：{error}",
                        index + 1,
                        model_id_hint(entry)
                    ))
                })?;
            model.normalize();
            data.push(model);
        }

        Ok(Self {
            object,
            data,
            extra,
        })
    }
}

fn available_ids(list: &ModelList) -> String {
    if list.data.is_empty() {
        return "无".to_owned();
    }
    list.data
        .iter()
        .map(|model| model.id.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

fn model_id_hint(value: &Value) -> String {
    value
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| "<缺失>".to_owned())
}

fn json_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEEPSEEK_SAMPLE: &str = r#"
    {
      "object": "list",
      "data": [
        {
          "id": "deepseek-flash",
          "object": "model",
          "owned_by": "deepseek",
          "name": "DeepSeek-V4.1-Flash",
          "context_window": 1048576,
          "max_output_tokens": 393216,
          "input_modalities": ["text", "image"],
          "output_modalities": ["text"],
          "effort": {
            "supported_levels": ["low", "high", "max"],
            "default_level": "high"
          },
          "api_capabilities": {
            "anthropic_messages": {
              "system_prompt_update": "in-history",
              "tool_update": "addition-only"
            }
          }
        },
        {
          "id": "deepseek-v4-pro",
          "object": "model",
          "owned_by": "deepseek",
          "name": "DeepSeek-V4-Pro",
          "context_window": 1048576,
          "max_output_tokens": 393216,
          "input_modalities": ["text"],
          "output_modalities": ["text"],
          "effort": {
            "supported_levels": ["low", "high", "max"],
            "default_level": "high"
          },
          "api_capabilities": {
            "anthropic_messages": {
              "system_prompt_update": "leading-only",
              "tool_update": "leading-only"
            }
          }
        }
      ]
    }
    "#;

    fn deepseek_sample() -> ModelsResponse {
        let raw: Value = serde_json::from_str(DEEPSEEK_SAMPLE).expect("示例 JSON 合法");
        let list = ModelList::from_value(&raw).expect("示例可解析");
        ModelsResponse { raw, list }
    }

    #[test]
    fn parses_deepseek_metadata() {
        let response = deepseek_sample();
        assert_eq!(response.list.object, "list");
        assert_eq!(response.list.data.len(), 2);

        let flash = response.list.get("deepseek-flash").expect("flash 存在");
        assert_eq!(flash.display_name(), "DeepSeek-V4.1-Flash");
        assert_eq!(flash.context_window, Some(1_048_576));
        assert_eq!(flash.max_output_tokens, Some(393_216));
        assert_eq!(
            flash.input_modalities.as_deref(),
            Some(["text".to_owned(), "image".to_owned()].as_slice())
        );

        let effort = flash.effort.as_ref().expect("effort 存在");
        assert_eq!(effort.supported_levels, ["low", "high", "max"]);
        assert_eq!(effort.default_level.as_deref(), Some("high"));

        let capabilities = flash
            .api_capabilities
            .as_ref()
            .and_then(|capabilities| capabilities.anthropic_messages.as_ref())
            .expect("anthropic_messages 存在");
        assert_eq!(
            capabilities.system_prompt_update.as_deref(),
            Some("in-history")
        );
        assert_eq!(capabilities.tool_update.as_deref(), Some("addition-only"));

        let pro = response.list.get("deepseek-v4-pro").expect("pro 存在");
        assert_eq!(
            pro.input_modalities.as_deref(),
            Some(["text".to_owned()].as_slice())
        );
    }

    #[test]
    fn falls_back_for_classic_openai_model() {
        let raw = json!({
            "object": "list",
            "data": [
                { "id": "gpt-x", "object": "model", "created": 1, "owned_by": "openai" }
            ],
            "total": 1
        });
        let list = ModelList::from_value(&raw).expect("经典 OpenAI 形状可解析");
        let model = list.get("gpt-x").expect("模型存在");
        assert_eq!(model.display_name(), "gpt-x");
        assert_eq!(model.context_window, None);
        assert_eq!(model.extra.get("created"), Some(&json!(1)));
        assert_eq!(list.extra.get("total"), Some(&json!(1)));
    }

    #[test]
    fn filters_and_omits_raw_data() {
        let value = deepseek_sample()
            .into_value(Some("deepseek-v4-pro"), false)
            .expect("过滤成功");
        assert_eq!(value["ok"], json!(true));
        assert_eq!(value["count"], json!(1));
        assert!(value.get("data").is_none());
        assert_eq!(value["models"][0]["id"], json!("deepseek-v4-pro"));
    }

    #[test]
    fn report_exposes_all_requested_metadata() {
        let value = deepseek_sample().into_value(None, true).expect("组装成功");
        let model = &value["models"][0];
        assert_eq!(model["name"], json!("DeepSeek-V4.1-Flash"));
        assert_eq!(model["context_window"], json!(1_048_576));
        assert_eq!(model["max_output_tokens"], json!(393_216));
        assert_eq!(model["input_modalities"], json!(["text", "image"]));
        assert_eq!(model["output_modalities"], json!(["text"]));
        assert_eq!(
            model["effort"]["supported_levels"],
            json!(["low", "high", "max"])
        );
        assert_eq!(model["effort"]["default_level"], json!("high"));
        assert_eq!(
            model["api_capabilities"]["anthropic_messages"]["tool_update"],
            json!("addition-only")
        );
        assert_eq!(value["data"]["object"], json!("list"));
    }

    #[test]
    fn unknown_model_is_an_error() {
        let error = deepseek_sample()
            .into_value(Some("missing"), false)
            .expect_err("不存在的模型应报错");
        assert!(error.to_string().contains("deepseek-flash"));
    }

    #[test]
    fn rejects_invalid_list_shape() {
        let error =
            ModelList::from_value(&json!({ "object": "list" })).expect_err("缺 data 应报错");
        assert!(error.to_string().contains("data"));
    }
}
