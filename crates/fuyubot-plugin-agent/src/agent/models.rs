//! 模型元数据：通过网关的 `models` 方法读取上游 `GET /models`，替代 agent 里
//! 写死的模型相关预算。
//!
//! 上游给的信息不一定齐全：经典 OpenAI `/models` 只有 `id` / `object` / `owned_by`，
//! DeepSeek 的 `listModels` 才会带 `context_window` / `max_output_tokens` / 模态 /
//! `effort` / `api_capabilities`。所以这里的策略是：
//!
//! - 能拿到元数据就用元数据推导预算；
//! - 拿不到就退回一组纯兜底值，**不臆造模型能力**；
//! - 列表按 TTL 缓存，避免每条 Telegram 消息都打一次 `/models`。
//!
//! `consts.rs` 不再持有这些模型预算；其余平台常量仍留在那里。

use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use fuyubot_plugin_api::{HostApi, HostExt, LogLevel};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// OpenRouter 模型目录；首次使用自动下载，之后只由 `/agent models update` 刷新。
pub const OPENROUTER_MODELS_URL: &str = "https://openrouter.ai/api/v1/models";
/// 模型列表缓存时长；上游模型配置一般不会分钟级变化。
const MODEL_CACHE_TTL: Duration = Duration::from_secs(300);
/// 本地 OpenRouter 表的格式版本，避免未来字段变化时误读旧文件。
const MODEL_TABLE_VERSION: u32 = 1;
/// 估算上下文容量时每个 token 对应的字符数；按中英混排取偏保守值。
const CHARS_PER_TOKEN: usize = 2;

/// 上游没有提供元数据时的兜底预算（保持原行为）。
const FALLBACK_TOOL_RESULT_MAX_CHARS: usize = 4_000;
const FALLBACK_TOOL_RESULT_PAGE_CHARS: usize = 3_500;
const FALLBACK_SUMMARY_MAX_CHARS: usize = 4_000;
const FALLBACK_COMPACT_MESSAGE_MAX_CHARS: usize = 4_000;
const FALLBACK_COMPACT_TRANSCRIPT_MAX_CHARS: usize = 120_000;
const FALLBACK_COMPACT_MAX_TOKENS: u32 = 2_048;

/// 本地缓存的 OpenRouter 模型表。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct ModelsFile {
    version: u32,
    source: String,
    updated_at: u64,
    models: Vec<ModelInfo>,
    /// 上游原始 `/models` 响应，保留完整模型表（agent 本身只读上面规范化后的字段）。
    raw: Option<Value>,
}

impl Default for ModelsFile {
    fn default() -> Self {
        Self {
            version: MODEL_TABLE_VERSION,
            source: OPENROUTER_MODELS_URL.to_owned(),
            updated_at: 0,
            models: Vec::new(),
            raw: None,
        }
    }
}

/// `GET /models` 里一个模型的已建模字段。
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct ModelInfo {
    pub id: String,
    pub name: Option<String>,
    pub context_window: Option<u64>,
    pub max_output_tokens: Option<u64>,
    pub input_modalities: Option<Vec<String>>,
    pub output_modalities: Option<Vec<String>>,
    pub effort: Option<Value>,
    pub api_capabilities: Option<Value>,
}

impl ModelInfo {
    /// 展示名：上游没给就用 id。
    pub fn display_name(&self) -> &str {
        self.name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(&self.id)
    }

    /// 诊断 / describe 用的 JSON。
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.display_name(),
            "context_window": self.context_window,
            "max_output_tokens": self.max_output_tokens,
            "input_modalities": self.input_modalities,
            "output_modalities": self.output_modalities,
            "effort": self.effort,
            "api_capabilities": self.api_capabilities,
        })
    }
}

/// 由模型元数据推导出的 agent 预算。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelBudget {
    /// 单次工具结果回填的最大字符数。
    pub tool_result_max_chars: usize,
    /// artifact 第一页 / 翻页的字符数。
    pub tool_result_page_chars: usize,
    /// 压缩摘要保存的最大字符数。
    pub summary_max_chars: usize,
    /// 压缩转录里单条消息的最大字符数。
    pub compact_message_max_chars: usize,
    /// 压缩转录的总字符上限。
    pub compact_transcript_max_chars: usize,
    /// 压缩请求的 max_tokens。
    pub compact_max_tokens: u32,
    /// 普通回复的默认 max_tokens；上游完全没给输出上限时为 None。
    pub response_max_tokens: Option<u32>,
}

impl Default for ModelBudget {
    fn default() -> Self {
        Self {
            tool_result_max_chars: FALLBACK_TOOL_RESULT_MAX_CHARS,
            tool_result_page_chars: FALLBACK_TOOL_RESULT_PAGE_CHARS,
            summary_max_chars: FALLBACK_SUMMARY_MAX_CHARS,
            compact_message_max_chars: FALLBACK_COMPACT_MESSAGE_MAX_CHARS,
            compact_transcript_max_chars: FALLBACK_COMPACT_TRANSCRIPT_MAX_CHARS,
            compact_max_tokens: FALLBACK_COMPACT_MAX_TOKENS,
            response_max_tokens: None,
        }
    }
}

impl ModelBudget {
    /// 按模型信息推导预算；字段缺失时逐项保留兜底值。
    pub fn from_model(model: Option<&ModelInfo>) -> Self {
        let mut budget = Self::default();
        let context_tokens = model
            .and_then(|model| model.context_window)
            .filter(|tokens| *tokens > 0);
        let max_output = model
            .and_then(|model| model.max_output_tokens)
            .filter(|tokens| *tokens > 0);

        if let Some(tokens) = context_tokens {
            let chars = usize::try_from(tokens)
                .unwrap_or(usize::MAX)
                .saturating_mul(CHARS_PER_TOKEN);
            budget.tool_result_max_chars = (chars / 32).clamp(1_000, 64_000);
            budget.tool_result_page_chars = (budget.tool_result_max_chars * 7 / 8).max(800);
            budget.summary_max_chars = (chars / 128).clamp(1_000, 32_000);
            budget.compact_message_max_chars = (chars / 64).clamp(1_000, 16_000);
            budget.compact_transcript_max_chars = (chars / 4 * 3).clamp(4_000, 1_000_000);
        }

        let output_limit = match (max_output, context_tokens) {
            (Some(max_output), Some(context)) => Some(min_tokens(max_output, context / 2)),
            (Some(max_output), None) => Some(u32::try_from(max_output).unwrap_or(u32::MAX)),
            // 上游只给了上下文窗口：按上下文 1/8 给出输出预算，仍然比网关默认值更贴合模型。
            (None, Some(context)) => Some(u32::try_from(context / 8).unwrap_or(u32::MAX)),
            (None, None) => None,
        }
        .filter(|tokens| *tokens > 0);

        if let Some(tokens) = output_limit {
            budget.compact_max_tokens = tokens;
            budget.response_max_tokens = Some(tokens);
        }
        budget
    }

    /// describe / 诊断用。
    pub fn to_json(self) -> Value {
        json!({
            "tool_result_max_chars": self.tool_result_max_chars,
            "tool_result_page_chars": self.tool_result_page_chars,
            "summary_max_chars": self.summary_max_chars,
            "compact_message_max_chars": self.compact_message_max_chars,
            "compact_transcript_max_chars": self.compact_transcript_max_chars,
            "compact_max_tokens": self.compact_max_tokens,
            "response_max_tokens": self.response_max_tokens,
        })
    }
}

fn min_tokens(left: u64, right: u64) -> u32 {
    u32::try_from(left.min(right)).unwrap_or(u32::MAX)
}

/// 一次解析后的模型：id + 上游元数据 + 推导预算。
#[derive(Debug, Clone, Default)]
pub struct ResolvedModel {
    pub id: String,
    pub info: Option<ModelInfo>,
    pub budget: ModelBudget,
}

impl ResolvedModel {
    /// 实际请求要下发的模型 id；空串表示交给网关默认。
    pub fn requested_id(&self) -> Option<&str> {
        let id = self.id.trim();
        (!id.is_empty()).then_some(id)
    }

    /// describe / 诊断用。
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.info.as_ref().map(ModelInfo::display_name),
            "context_window": self.info.as_ref().and_then(|info| info.context_window),
            "max_output_tokens": self.info.as_ref().and_then(|info| info.max_output_tokens),
            "budget": self.budget.to_json(),
        })
    }
}

/// 手动刷新 OpenRouter 模型表的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelUpdate {
    pub count: usize,
    pub local_path: PathBuf,
    pub updated_at: u64,
}

/// 模型列表缓存 + 解析。
#[derive(Debug)]
pub struct ModelCatalog {
    cache: Mutex<Option<Snapshot>>,
    /// 本地 OpenRouter 表路径（首次使用自动写入，命令刷新时覆盖）。
    cache_path: PathBuf,
}

#[derive(Debug, Clone)]
struct Snapshot {
    fetched_at: Instant,
    models: Vec<ModelInfo>,
    default_model: Option<String>,
}

impl Snapshot {
    fn load(host: &HostApi, cache_path: &Path) -> Self {
        let default_model = gateway_default_model(host);
        let gateway_models = match fetch_models(host) {
            Ok(models) => models,
            Err(error) => {
                host.warn(&format!("agent: 读取模型列表失败：{error}"));
                Vec::new()
            }
        };
        let openrouter_models = openrouter_models(host, cache_path);
        let models = merge_models(gateway_models, &openrouter_models);
        Self {
            fetched_at: Instant::now(),
            models,
            default_model,
        }
    }
}

impl ModelCatalog {
    /// 指定本地表路径。
    pub fn new(cache_path: PathBuf) -> Self {
        Self {
            cache: Mutex::new(None),
            cache_path,
        }
    }

    /// 解析本次请求实际使用的模型。
    ///
    /// 选择顺序：调用方指定 → agent 配置 → 网关 `describe.default_model` →
    /// `/models` 第一个模型。模型元数据可能不存在，预算会逐项回退。
    pub fn resolve(
        &self,
        host: &HostApi,
        requested: Option<&str>,
        configured: &str,
    ) -> ResolvedModel {
        let snapshot = self.snapshot(host);
        resolve_from_snapshot(&snapshot, requested, configured)
    }

    /// 手动刷新 OpenRouter 表：下载、原子落盘，并让内存快照失效。
    pub fn refresh_openrouter(&self, host: &HostApi) -> Result<ModelUpdate, String> {
        let (models, raw) = fetch_openrouter_models()?;
        let updated_at = crate::unix_now();
        save_models_file(&self.cache_path, &models, raw, updated_at)?;
        host.info(&format!(
            "agent: OpenRouter 模型表已更新（{} 个模型，{}）",
            models.len(),
            self.cache_path.display()
        ));
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        *cache = None;
        Ok(ModelUpdate {
            count: models.len(),
            local_path: self.cache_path.clone(),
            updated_at,
        })
    }

    /// 只读缓存：describe / status 用，不发网络请求。
    pub fn resolve_cached(
        &self,
        requested: Option<&str>,
        configured: &str,
    ) -> Option<ResolvedModel> {
        let cache = self
            .cache
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        cache
            .as_ref()
            .map(|snapshot| resolve_from_snapshot(snapshot, requested, configured))
    }

    fn snapshot(&self, host: &HostApi) -> Snapshot {
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(snapshot) = cache.as_ref()
            && snapshot.fetched_at.elapsed() < MODEL_CACHE_TTL
        {
            return snapshot.clone();
        }
        let snapshot = Snapshot::load(host, &self.cache_path);
        *cache = Some(snapshot.clone());
        snapshot
    }
}

fn resolve_from_snapshot(
    snapshot: &Snapshot,
    requested: Option<&str>,
    configured: &str,
) -> ResolvedModel {
    let requested = clean_model_id(requested);
    let configured = clean_model_id(Some(configured));
    let id = requested
        .or(configured)
        .or_else(|| snapshot.default_model.clone())
        .or_else(|| snapshot.models.first().map(|model| model.id.clone()))
        .unwrap_or_default();
    let info = find_model_info(&snapshot.models, &id).cloned();
    let budget = ModelBudget::from_model(info.as_ref());
    ResolvedModel { id, info, budget }
}

/// 网关列表为主，OpenRouter 只补缺失字段。
///
/// OpenRouter 的 id 通常是 `provider/model`，而网关可能只写 `model`；匹配时先精确、
/// 再忽略大小写，最后比较最后一段。网关完全没有返回模型时，退回使用 OpenRouter 表。
fn merge_models(mut gateway: Vec<ModelInfo>, openrouter: &[ModelInfo]) -> Vec<ModelInfo> {
    if gateway.is_empty() {
        return openrouter.to_vec();
    }
    for model in &mut gateway {
        let Some(extra) = find_model_info(openrouter, &model.id).cloned() else {
            continue;
        };
        if model.display_name() == model.id {
            model.name = extra.name;
        }
        if model.context_window.is_none() {
            model.context_window = extra.context_window;
        }
        if model.max_output_tokens.is_none() {
            model.max_output_tokens = extra.max_output_tokens;
        }
        if model.input_modalities.is_none() {
            model.input_modalities = extra.input_modalities;
        }
        if model.output_modalities.is_none() {
            model.output_modalities = extra.output_modalities;
        }
        if model.effort.is_none() {
            model.effort = extra.effort;
        }
        if model.api_capabilities.is_none() {
            model.api_capabilities = extra.api_capabilities;
        }
    }
    gateway
}

fn find_model_info<'a>(models: &'a [ModelInfo], id: &str) -> Option<&'a ModelInfo> {
    let id = id.trim();
    if id.is_empty() {
        return None;
    }
    models
        .iter()
        .find(|model| model.id == id)
        .or_else(|| {
            models
                .iter()
                .find(|model| model.id.eq_ignore_ascii_case(id))
        })
        .or_else(|| {
            let leaf = model_leaf(id);
            models
                .iter()
                .find(|model| model_leaf(&model.id).eq_ignore_ascii_case(leaf))
        })
}

fn model_leaf(id: &str) -> &str {
    id.rsplit('/').next().unwrap_or(id)
}

fn openrouter_models(host: &HostApi, path: &Path) -> Vec<ModelInfo> {
    match read_models_file(path) {
        Ok(file)
            if file.version == MODEL_TABLE_VERSION
                && file.source == OPENROUTER_MODELS_URL
                && !file.models.is_empty() =>
        {
            host.log(
                LogLevel::Debug,
                &format!(
                    "agent: 使用本地 OpenRouter 模型表（{} 个模型，updated_at={}，raw={}）",
                    file.models.len(),
                    file.updated_at,
                    file.raw.is_some()
                ),
            );
            return file.models;
        }
        Ok(file) if file.version != MODEL_TABLE_VERSION || file.source != OPENROUTER_MODELS_URL => {
            host.warn(&format!(
                "agent: OpenRouter 模型表元信息不匹配（version={}，source={}），将重新下载",
                file.version, file.source
            ));
        }
        Ok(_) => {}
        Err(error) => host.warn(&format!("agent: 读取 OpenRouter 模型表失败：{error}")),
    }
    match download_and_save_models(path) {
        Ok(models) => {
            host.info(&format!(
                "agent: 已下载 OpenRouter 模型表（{} 个模型，{}）",
                models.len(),
                path.display()
            ));
            models
        }
        Err(error) => {
            host.warn(&format!("agent: 下载 OpenRouter 模型表失败：{error}"));
            Vec::new()
        }
    }
}

fn read_models_file(path: &Path) -> Result<ModelsFile, String> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Ok(ModelsFile::default());
        }
        Err(error) => {
            return Err(format!("读 {} 失败：{error}", path.display()));
        }
    };
    serde_json::from_str(&text).map_err(|error| format!("解析 {} 失败：{error}", path.display()))
}

fn download_and_save_models(path: &Path) -> Result<Vec<ModelInfo>, String> {
    let (models, raw) = fetch_openrouter_models()?;
    save_models_file(path, &models, raw, crate::unix_now())?;
    Ok(models)
}

fn save_models_file(
    path: &Path,
    models: &[ModelInfo],
    raw: Value,
    updated_at: u64,
) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("创建目录 {} 失败：{error}", parent.display()))?;
    }
    let file = ModelsFile {
        version: MODEL_TABLE_VERSION,
        source: OPENROUTER_MODELS_URL.to_owned(),
        updated_at,
        models: models.to_vec(),
        raw: Some(raw),
    };
    let bytes = serde_json::to_vec_pretty(&file)
        .map_err(|error| format!("序列化 OpenRouter 模型表失败：{error}"))?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("openrouter.json");
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let tmp = parent.join(format!(
        ".{file_name}.{}.{}.tmp",
        std::process::id(),
        crate::unix_now()
    ));

    let result = (|| -> std::io::Result<()> {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)
    })();
    if result.is_ok() {
        return Ok(());
    }
    if path.exists() {
        // Windows 上 rename 覆盖已存在文件可能失败：退化为删除旧文件后再 rename。
        if let Err(error) = fs::remove_file(path) {
            let _ = fs::remove_file(&tmp);
            return Err(format!("删除旧模型表 {} 失败：{error}", path.display()));
        }
        return fs::rename(&tmp, path)
            .map_err(|error| format!("写入模型表 {} 失败：{error}", path.display()));
    }
    let _ = fs::remove_file(&tmp);
    result.map_err(|error| format!("写入模型表 {} 失败：{error}", path.display()))
}

fn fetch_openrouter_models() -> Result<(Vec<ModelInfo>, Value), String> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(15))
        .timeout(Duration::from_secs(60))
        .user_agent(concat!("fuyubot-plugin-agent/", env!("CARGO_PKG_VERSION")))
        .build();
    let response = agent
        .get(OPENROUTER_MODELS_URL)
        .call()
        .map_err(|error| format!("GET {OPENROUTER_MODELS_URL} 失败：{error}"))?;
    let text = response
        .into_string()
        .map_err(|error| format!("读 OpenRouter 响应失败：{error}"))?;
    let value: Value = serde_json::from_str(&text)
        .map_err(|error| format!("OpenRouter 响应不是 JSON：{error}"))?;
    let models = parse_openrouter_models(&value)?;
    Ok((models, value))
}

fn parse_openrouter_models(value: &Value) -> Result<Vec<ModelInfo>, String> {
    let entries = value
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| "OpenRouter 响应缺少 data 数组".to_owned())?;
    let mut models = Vec::with_capacity(entries.len());
    for entry in entries {
        let Some(id) = entry
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let context_window = entry
            .get("context_length")
            .and_then(Value::as_u64)
            .or_else(|| {
                entry
                    .pointer("/top_provider/context_length")
                    .and_then(Value::as_u64)
            });
        let max_output_tokens = entry
            .get("max_output_tokens")
            .and_then(Value::as_u64)
            .or_else(|| {
                entry
                    .pointer("/top_provider/max_completion_tokens")
                    .and_then(Value::as_u64)
            });
        models.push(ModelInfo {
            id: id.to_owned(),
            name: entry
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(ToOwned::to_owned),
            context_window,
            max_output_tokens,
            input_modalities: modalities(entry, "input_modalities"),
            output_modalities: modalities(entry, "output_modalities"),
            effort: None,
            api_capabilities: None,
        });
    }
    if models.is_empty() {
        return Err("OpenRouter 模型表为空".to_owned());
    }
    Ok(models)
}

fn modalities(entry: &Value, key: &str) -> Option<Vec<String>> {
    entry
        .pointer(&format!("/architecture/{key}"))
        .or_else(|| entry.get(key))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(ToOwned::to_owned)
                .collect::<Vec<_>>()
        })
        .filter(|items| !items.is_empty())
}

fn clean_model_id(model: Option<&str>) -> Option<String> {
    model
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(ToOwned::to_owned)
}

fn gateway_default_model(host: &HostApi) -> Option<String> {
    let raw = host
        .call_service(crate::GATEWAY_SERVICE, "describe", "{}")
        .ok()?;
    let value: Value = serde_json::from_str(&raw).ok()?;
    value
        .get("default_model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(ToOwned::to_owned)
}

fn fetch_models(host: &HostApi) -> Result<Vec<ModelInfo>, String> {
    let payload = json!({ "include_raw": false }).to_string();
    let raw = host
        .call_service(crate::GATEWAY_SERVICE, "models", &payload)
        .map_err(|error| format!("调用网关 models 失败：{error}"))?;
    let response: Value = serde_json::from_str(&raw)
        .map_err(|error| format!("网关 models 响应不是 JSON：{error}"))?;
    if response.get("ok").and_then(Value::as_bool) == Some(false) {
        return Err(response
            .get("error")
            .or_else(|| response.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("网关 models 返回失败")
            .to_owned());
    }
    let entries = response
        .get("models")
        .and_then(Value::as_array)
        .or_else(|| response.get("data").and_then(Value::as_array))
        .or_else(|| response.pointer("/data/data").and_then(Value::as_array))
        .ok_or_else(|| "网关 models 响应缺少 models 数组".to_owned())?;
    let mut models = Vec::with_capacity(entries.len());
    for entry in entries {
        let model = serde_json::from_value::<ModelInfo>(entry.clone())
            .map_err(|error| format!("模型条目解析失败：{error}"))?;
        if !model.id.trim().is_empty() {
            models.push(model);
        }
    }
    Ok(models)
}
