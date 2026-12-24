//! OpenAI-compatible Chat Completions backend over native WinHTTP with
//! connection pooling, SSE streaming, Qwen-MT cumulative snapshots,
//! provider presets, model discovery, and automatic non-streaming fallback on 400/422/501.

use crate::core::backend::{
    check_cancelled, clean_translation_text, validated_source, PartialThrottler, TranslationEngine,
    TranslationError, MAX_RESPONSE_BYTES,
};
pub use crate::core::backend::ThinkAnswerFilter;
use crate::core::cancel::CancelToken;
use crate::core::config::{
    cloud_completion_url, normalize_base_url, validate_cloud_settings, CloudSettings,
};
use crate::core::glossary::{Glossary, MAX_PROMPT_TERMS};
use crate::core::languages::{
    language_label, looks_like_wrong_target_language, qwen_mt_language_name, resolve_target,
};
use crate::core::prompt::{build_instruction, TranslationTone};
use crate::platform::screenshot::{encode_image_data_uri, PNG_SIGNATURE};
use crate::platform::winhttp::{HttpClient, HttpError, ParsedUrl, ProxyMode};
use serde::de::{self, Deserialize, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::Serialize;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io::BufRead;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Standard SSE streams carry substantial per-token JSON envelope overhead (~250-600 B/token).
/// Allow generous wire framing (16 MiB) while keeping decoded text bounded at `MAX_RESPONSE_BYTES` (1 MiB).
pub const MAX_SSE_WIRE_BYTES: usize = 16 * MAX_RESPONSE_BYTES;

/// Cumulative streams resend prior content in every SSE event; transport limit
/// is larger while the decoded result remains bounded by `MAX_RESPONSE_BYTES`.
pub const MAX_CUMULATIVE_STREAM_BYTES: usize = 64 * MAX_RESPONSE_BYTES;

const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
const MAX_VISION_PNG_BYTES: usize = 20 * 1024 * 1024;
const MAX_TRANSIENT_RETRIES: u32 = 2;
const MAX_RETRY_AFTER_SECS: u64 = 15;
const MAX_ERROR_DETAIL_CHARS: usize = 240;

static JITTER_SEQ: AtomicU64 = AtomicU64::new(1);

const MAX_ENDPOINT_CAPS_ENTRIES: usize = 256;

/// Process-wide per-`(base_url, model)` capability rejection bitmap learned from HTTP 400/422/501
/// responses so models like `o3-mini` or strict relay gateways do not pay an extra HTTP 400 RTT
/// on every subsequent request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EndpointCaps(pub u32);

impl EndpointCaps {
    pub const NONE: Self = Self(0);
    pub const NO_TEMPERATURE: Self = Self(1 << 0);
    pub const NO_THINKING: Self = Self(1 << 1);
    pub const NO_DOMAINS: Self = Self(1 << 2);
    pub const NO_TRANSLATION_OPTIONS: Self = Self(1 << 3);
    pub const NO_STREAM: Self = Self(1 << 4);

    #[inline]
    pub const fn contains(self, flag: Self) -> bool {
        (self.0 & flag.0) == flag.0
    }

    #[inline]
    pub const fn union(self, flag: Self) -> Self {
        Self(self.0 | flag.0)
    }
}

fn endpoint_caps_store() -> &'static Mutex<HashMap<(String, String), EndpointCaps>> {
    static STORE: OnceLock<Mutex<HashMap<(String, String), EndpointCaps>>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn endpoint_caps_key(base_url: &str, model: &str) -> (String, String) {
    (
        base_url.trim().trim_end_matches('/').to_ascii_lowercase(),
        model.trim().to_ascii_lowercase(),
    )
}

/// Query cached capability flags for a `(base_url, model)` pair.
pub fn get_endpoint_caps(base_url: &str, model: &str) -> EndpointCaps {
    let key = endpoint_caps_key(base_url, model);
    endpoint_caps_store()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .copied()
        .unwrap_or(EndpointCaps::NONE)
}

/// Record a rejected capability flag for `(base_url, model)`.
pub fn mark_endpoint_cap(base_url: &str, model: &str, flag: EndpointCaps) {
    let key = endpoint_caps_key(base_url, model);
    let mut guard = endpoint_caps_store()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if guard.len() >= MAX_ENDPOINT_CAPS_ENTRIES && !guard.contains_key(&key) {
        guard.clear();
    }
    let entry = guard.entry(key).or_insert(EndpointCaps::NONE);
    *entry = entry.union(flag);
}

/// Clear all cached per-endpoint capability flags (for tests or after settings changes).
pub fn reset_endpoint_caps() {
    endpoint_caps_store()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
}

/// Built-in OpenAI-compatible cloud / local provider preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderPreset {
    pub id: &'static str,
    pub name: &'static str,
    pub base_url: &'static str,
    pub default_model: &'static str,
    pub requires_key: bool,
}

/// Curated list of popular cloud and local OpenAI-compatible translation providers.
pub const PROVIDER_PRESETS: &[ProviderPreset] = &[
    ProviderPreset {
        id: "dashscope",
        name: "阿里云百炼 (Qwen-MT)",
        base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1",
        default_model: "qwen-mt-turbo",
        requires_key: true,
    },
    ProviderPreset {
        id: "deepseek",
        name: "DeepSeek",
        base_url: "https://api.deepseek.com/v1",
        default_model: "deepseek-chat",
        requires_key: true,
    },
    ProviderPreset {
        id: "openai",
        name: "OpenAI",
        base_url: "https://api.openai.com/v1",
        default_model: "gpt-4o-mini",
        requires_key: true,
    },
    ProviderPreset {
        id: "zhipu",
        name: "智谱 GLM",
        base_url: "https://open.bigmodel.cn/api/paas/v4",
        default_model: "glm-4-flash",
        requires_key: true,
    },
    ProviderPreset {
        id: "siliconflow",
        name: "硅基流动 (SiliconFlow)",
        base_url: "https://api.siliconflow.cn/v1",
        default_model: "Qwen/Qwen2.5-7B-Instruct",
        requires_key: true,
    },
    ProviderPreset {
        id: "openrouter",
        name: "OpenRouter",
        base_url: "https://openrouter.ai/api/v1",
        default_model: "google/gemini-2.0-flash-001",
        requires_key: true,
    },
    ProviderPreset {
        id: "volcengine",
        name: "火山方舟 (Doubao)",
        base_url: "https://ark.cn-beijing.volces.com/api/v3",
        default_model: "doubao-1-5-lite-32k-250115",
        requires_key: true,
    },
    ProviderPreset {
        id: "gemini",
        name: "Google Gemini (OpenAI 兼容)",
        base_url: "https://generativelanguage.googleapis.com/v1beta/openai",
        default_model: "gemini-2.5-flash",
        requires_key: true,
    },
    ProviderPreset {
        id: "ollama",
        name: "Ollama (本地)",
        base_url: "http://127.0.0.1:11434/v1",
        default_model: "qwen2.5:7b",
        requires_key: false,
    },
    ProviderPreset {
        id: "lmstudio",
        name: "LM Studio (本地)",
        base_url: "http://127.0.0.1:1234/v1",
        default_model: "local-model",
        requires_key: false,
    },
];

/// Provider-specific request field used to suppress chain-of-thought reasoning on hybrid
/// reasoning models when「极速翻译（抑制思考链）」is enabled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThinkingSuppressionParam {
    EnableThinkingFalse,
    ThinkingDisabled,
    ReasoningEffort(&'static str),
}

/// Determine whether a `(base_url, model)` pair corresponds to a hybrid reasoning model that
/// supports disabling/minimizing reasoning tokens for low-latency translation.
pub fn thinking_suppression_param(base_url: &str, model: &str) -> Option<ThinkingSuppressionParam> {
    if is_qwen_mt_model(model) {
        return None;
    }
    let u = base_url.trim().to_ascii_lowercase();
    let full = model.trim().to_ascii_lowercase();
    let leaf = full.rsplit('/').next().unwrap_or(full.as_str());

    // Volcengine Doubao hybrid thinking models (`doubao-seed-*`, `doubao-1-5-thinking-*`, `doubao-1-6*`)
    if (u.contains("volces.com") && (leaf.contains("doubao") || leaf.contains("seed") || leaf.contains("thinking")))
        || leaf.starts_with("doubao-seed")
        || (leaf.starts_with("doubao-") && (leaf.contains("thinking") || leaf.contains("1-6") || leaf.contains("1.6") || leaf.contains("2-0")))
    {
        return Some(ThinkingSuppressionParam::ThinkingDisabled);
    }

    // Zhipu GLM-4.5 / GLM-4.6 / GLM-4.7 / GLM-5 / GLM-Z1 hybrid thinking models
    if leaf.starts_with("glm-4.5")
        || leaf.starts_with("glm-4.6")
        || leaf.starts_with("glm-4.7")
        || leaf.starts_with("glm-5")
        || leaf.contains("glm-z1")
        || (u.contains("bigmodel.cn") && leaf.contains("thinking"))
    {
        return Some(ThinkingSuppressionParam::ThinkingDisabled);
    }

    // Google Gemini 2.5+ / 3.x (OpenAI compat endpoint or OpenRouter)
    if leaf.contains("gemini-2.5") || leaf.contains("gemini-3") {
        return Some(ThinkingSuppressionParam::ReasoningEffort("none"));
    }

    // OpenAI reasoning series (`o1`, `o3`, `o4-mini`, `gpt-5`)
    if leaf == "o1"
        || leaf.starts_with("o1-")
        || leaf == "o3"
        || leaf.starts_with("o3-")
        || leaf.starts_with("o4-")
        || leaf == "gpt-5"
        || leaf.starts_with("gpt-5-")
    {
        return Some(ThinkingSuppressionParam::ReasoningEffort("low"));
    }

    // Qwen3 / QwQ / DeepSeek-R1 / DeepSeek-Reasoner / DeepSeek-V3.1+ / Hunyuan-T1 / generic thinking models
    if leaf.contains("qwen3")
        || leaf.contains("qwen-3")
        || leaf.contains("qwq")
        || leaf.contains("deepseek-r1")
        || leaf.contains("deepseek-reasoner")
        || leaf.contains("deepseek-v3.1")
        || leaf.contains("deepseek-v3.2")
        || leaf.contains("hunyuan-t1")
        || leaf.contains("hunyuan-a13b")
        || leaf.contains("thinking")
        || leaf.contains("reasoner")
    {
        return Some(ThinkingSuppressionParam::EnableThinkingFalse);
    }

    None
}

/// Returns `true` for Alibaba Qwen-MT dedicated machine translation models (`qwen-mt-plus`,
/// `qwen-mt-turbo`, `qwen-mt-flash`, `qwen-mt-lite`, `qwen-mt-max`, `qwen-mt-pro`).
pub fn is_qwen_mt_model(model: &str) -> bool {
    let family = model
        .trim()
        .rsplit('/')
        .next()
        .unwrap_or(model)
        .to_ascii_lowercase();
    let Some(rest) = family.strip_prefix("qwen-mt-") else {
        return false;
    };
    let tier = rest.split('-').next().unwrap_or("");
    matches!(tier, "plus" | "turbo" | "flash" | "lite" | "max" | "pro")
}

/// Returns `true` for Qwen-MT models whose OpenAI-compatible SSE streams resend
/// full cumulative snapshots in each `delta.content` frame instead of deltas.
pub fn is_cumulative_stream_model(model: &str) -> bool {
    is_qwen_mt_model(model)
}

/// Strategy for multimodal Vision-LLM direct screenshot translation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VisionMode {
    /// Automatically use direct Vision-LLM when the configured cloud model looks multimodal,
    /// transparently falling back to local OCR + text translation otherwise.
    #[default]
    Auto,
    /// Always attempt direct Vision-LLM for cloud profiles (falling back to OCR if the endpoint
    /// rejects `image_url`).
    Always,
    /// Disable Vision-LLM screenshot upload and always use local OCR + text translation.
    Off,
}

impl VisionMode {
    pub fn from_pref(pref: &str) -> Self {
        match pref.trim().to_ascii_lowercase().as_str() {
            "always" | "on" | "force" => Self::Always,
            "off" | "disabled" | "ocr" => Self::Off,
            _ => Self::Auto,
        }
    }

    pub fn as_pref(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Always => "always",
            Self::Off => "off",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "自动（识别多模态模型）",
            Self::Always => "始终直译（Vision）",
            Self::Off => "关闭（仅本地 OCR）",
        }
    }
}

/// Heuristic detector for common OpenAI-compatible Vision-LLM model identifiers
/// (OpenAI GPT-4o/4.1/5/o1/o3/o4, Qwen-VL/QVQ, Gemini, Claude 3/4, GLM-4V/4.xV,
/// Kimi K2.5, Pixtral, LLaVA, InternVL, MiniCPM-V, and `-vision`/`-vl`/`vl-` tokens),
/// while rejecting text-only models such as `qwen-mt-plus`, `deepseek-chat`,
/// `deepseek-r1`, `gpt-3.5-turbo`, and `qwen2.5-7b-instruct`.
pub fn is_likely_vision_model(model: &str) -> bool {
    let trimmed = model.trim();
    if trimmed.is_empty() {
        return false;
    }
    let tail = trimmed
        .rsplit('/')
        .next()
        .unwrap_or(trimmed)
        .to_ascii_lowercase();
    if tail.is_empty() {
        return false;
    }

    let tokens: Vec<&str> = tail
        .split(['-', '_', ':', ' ', '.'])
        .filter(|s| !s.is_empty())
        .collect();

    if tokens.iter().any(|&t| {
        matches!(
            t,
            "embedding"
                | "embeddings"
                | "embed"
                | "rerank"
                | "reranker"
                | "whisper"
                | "tts"
                | "stt"
                | "moderation"
        )
    }) {
        return false;
    }

    let has_prefix_bound = |s: &str, prefix: &str| -> bool {
        if let Some(rest) = s.strip_prefix(prefix) {
            rest.is_empty()
                || rest.starts_with('-')
                || rest.starts_with('_')
                || rest.starts_with(':')
                || rest.starts_with('.')
                || rest.starts_with(' ')
        } else {
            false
        }
    };

    let base = tail.split(':').next().unwrap_or(&tail);

    // 1. OpenAI multimodal families
    if has_prefix_bound(base, "gpt-4o")
        || has_prefix_bound(base, "chatgpt-4o")
        || has_prefix_bound(base, "gpt-4.1")
        || has_prefix_bound(base, "gpt-4.5")
        || has_prefix_bound(base, "gpt-5")
        || has_prefix_bound(base, "o1")
        || has_prefix_bound(base, "o3")
        || has_prefix_bound(base, "o4")
    {
        return true;
    }

    // 2. Qwen multimodal families (Qwen-VL, Qwen2/2.5/3-VL, QVQ, Qwen-Omni)
    if has_prefix_bound(base, "qwen-vl")
        || has_prefix_bound(base, "qwen2-vl")
        || has_prefix_bound(base, "qwen2.5-vl")
        || has_prefix_bound(base, "qwen2.5vl")
        || has_prefix_bound(base, "qwen3-vl")
        || has_prefix_bound(base, "qwen3vl")
        || has_prefix_bound(base, "qvq")
        || (base.starts_with("qwen") && tokens.contains(&"omni"))
    {
        return true;
    }

    // 3. Google Gemini (non-embedding)
    if has_prefix_bound(base, "gemini") {
        return true;
    }

    // 4. Anthropic Claude 3 & 4
    if has_prefix_bound(base, "claude-3")
        || has_prefix_bound(base, "claude-4")
        || has_prefix_bound(base, "claude-sonnet-4")
        || has_prefix_bound(base, "claude-opus-4")
        || has_prefix_bound(base, "claude-haiku-4")
    {
        return true;
    }

    // 5. Zhipu GLM vision models (`glm-4v`, `glm-4.1v`, `glm-4.5v`, `glm-4.6v`, `glm-5v`, ...)
    if let Some(after_glm) = base.strip_prefix("glm-") {
        let bytes = after_glm.as_bytes();
        let mut i = 0;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i > 0 && i < bytes.len() && bytes[i] == b'.' {
            let dot = i;
            i += 1;
            let mut frac = 0;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
                frac += 1;
            }
            if frac == 0 {
                i = dot;
            }
        }
        if i > 0 && i < bytes.len() && bytes[i] == b'v' {
            let after_v = &after_glm[i + 1..];
            if after_v.is_empty()
                || after_v.starts_with('-')
                || after_v.starts_with('_')
                || after_v.starts_with(':')
            {
                return true;
            }
        }
    }

    // 6. Moonshot Kimi K2.5
    if has_prefix_bound(base, "kimi-k2.5") {
        return true;
    }

    // 7. Popular open-weight / third-party VLMs
    if has_prefix_bound(base, "pixtral")
        || has_prefix_bound(base, "llava")
        || has_prefix_bound(base, "bakllava")
        || base.strip_prefix("internvl").is_some_and(|rest| {
            rest.is_empty()
                || rest
                    .bytes()
                    .next()
                    .is_some_and(|b| b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.' | b':'))
        })
        || has_prefix_bound(base, "minicpm-v")
        || has_prefix_bound(base, "minicpm-o")
        || base.starts_with("cogvlm")
        || has_prefix_bound(base, "molmo")
        || has_prefix_bound(base, "paligemma")
        || has_prefix_bound(base, "step-1v")
        || has_prefix_bound(base, "step-1o")
    {
        return true;
    }

    // 8. Generic delimiter-bounded `-vision`, `vl-` / `-vl`, `vl2`..`vl9`, `vlm`, `multimodal`
    for &tok in &tokens {
        if matches!(tok, "vision" | "vl" | "vlm" | "multimodal") {
            return true;
        }
        if let Some(after_vl) = tok.strip_prefix("vl") {
            if !after_vl.is_empty() && after_vl.bytes().all(|b| b.is_ascii_digit()) {
                return true;
            }
        }
    }

    false
}

/// Decide whether a cloud model should use direct multimodal Vision-LLM translation under `mode`.
pub fn should_use_vision(mode: VisionMode, model: &str) -> bool {
    match mode {
        VisionMode::Off => false,
        VisionMode::Always => !model.trim().is_empty(),
        VisionMode::Auto => is_likely_vision_model(model),
    }
}

/// Build the `(system_prompt, user_text)` pair for direct multimodal screenshot translation,
/// honoring target language (including `"auto"` CN↔EN), tone preset, and active glossary terms.
pub fn build_vision_prompts(
    target: &str,
    tone: Option<&str>,
    glossary: Option<&Glossary>,
) -> Result<(String, String), TranslationError> {
    let Some(target_label) = language_label(target) else {
        return Err(TranslationError::Other("请选择支持的目标语言。".into()));
    };

    let (target_rule, user_text) = if target == "auto" {
        (
            "如果截图中的主要文字为中文，请直接翻译为英语；如果主要文字为其他语言，请直接翻译为简体中文。"
                .to_string(),
            "请直接识别并翻译这张截图中的全部可见文字（中文译为英语，其他语言译为简体中文）。只输出译文。"
                .to_string(),
        )
    } else {
        (
            format!("请将截图中的全部可见文字直接翻译为{target_label}。"),
            format!("请直接识别并翻译这张截图中的全部可见文字为{target_label}。只输出译文。"),
        )
    };

    let mut system = String::from(
        "你是专业、精准的多模态截屏翻译助手。请完整识别并忠实翻译截图中的所有可见文字，\
         包括正文段落、标题、数学公式、表格、代码注释以及软件界面标签/按钮，并尽量保留原有的段落、列表和表格结构。\n",
    );
    system.push_str(&target_rule);

    if glossary.is_none_or(|g| g.protect_literals) {
        system.push_str("\n请准确保留数学公式、代码标识符、命令行、URL 与专有名词。");
    }

    if let Some(tone_code) = tone {
        if let Some(guide) = TranslationTone::from_code(tone_code).guidance() {
            system.push_str("\n风格要求：");
            system.push_str(guide);
        }
    }

    if let Some(g) = glossary {
        let mut lines: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let active: Vec<_> = if target == "auto" {
            let mut combined = g.active_entries("zh");
            combined.extend(g.active_entries("en"));
            combined
        } else {
            g.active_entries(target)
        };
        for entry in active {
            let key = entry.source.to_lowercase();
            if !seen.insert(key) {
                continue;
            }
            if entry.translation.is_empty() {
                lines.push(format!("- \"{}\" -> 保持原文不译", entry.source));
            } else {
                lines.push(format!("- \"{}\" -> \"{}\"", entry.source, entry.translation));
            }
            if lines.len() >= MAX_PROMPT_TERMS {
                break;
            }
        }
        if !lines.is_empty() {
            system.push_str("\n术语表约束（截图中出现以下术语时请严格采用对应译法）：\n");
            system.push_str(&lines.join("\n"));
        }
    }

    system.push_str(
        "\n严格要求：只输出最终译文，不要复述原文，不要添加“翻译如下”“截图内容为”等寒暄、说明或多余的代码块包裹。",
    );

    Ok((system, user_text))
}

/// Thread-safe WinHTTP session pool that reuses a single `Arc<HttpClient>`
/// across requests so repeated cloud translations avoid re-creating WinHTTP
/// sessions and re-doing TCP/TLS handshakes.
#[derive(Default)]
pub struct CloudClientPool {
    proxy_mode: Mutex<ProxyMode>,
    client: Mutex<Option<Arc<HttpClient>>>,
}

impl CloudClientPool {
    pub fn new() -> Self {
        Self::default()
    }

    /// Construct a pool configured with an explicit [`ProxyMode`].
    pub fn new_with_proxy(proxy_mode: ProxyMode) -> Self {
        Self {
            proxy_mode: Mutex::new(proxy_mode),
            client: Mutex::new(None),
        }
    }

    /// Process-wide shared pool for callers that do not own a dedicated pool.
    pub fn shared() -> &'static Self {
        static SHARED: OnceLock<CloudClientPool> = OnceLock::new();
        SHARED.get_or_init(CloudClientPool::new)
    }

    /// Return the configured [`ProxyMode`] for this pool.
    pub fn proxy_mode(&self) -> ProxyMode {
        *self.proxy_mode.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Update the pool's [`ProxyMode`]; if it changed, the cached WinHTTP session
    /// will be recreated with the new proxy policy on the next request.
    pub fn set_proxy_mode(&self, proxy_mode: ProxyMode) {
        let mut mode_guard = self.proxy_mode.lock().unwrap_or_else(|e| e.into_inner());
        if *mode_guard != proxy_mode {
            *mode_guard = proxy_mode;
            let mut client_guard = self.client.lock().unwrap_or_else(|e| e.into_inner());
            *client_guard = None;
        }
    }

    /// Immediately abort all active WinHTTP requests on the pooled client (`<1ms`).
    pub fn abort_active_requests(&self) {
        let existing = {
            let guard = self.client.lock().unwrap_or_else(|e| e.into_inner());
            guard.as_ref().map(Arc::clone)
        };
        if let Some(client) = existing {
            client.abort_active_requests();
        }
    }

    /// Acquire the pooled `Arc<HttpClient>`, lazily creating it on first use.
    pub fn client(&self) -> Result<Arc<HttpClient>, String> {
        let mode = *self.proxy_mode.lock().unwrap_or_else(|e| e.into_inner());
        let mut guard = self.client.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.as_ref() {
            if existing.proxy_mode() == mode {
                return Ok(Arc::clone(existing));
            }
        }
        let created = Arc::new(HttpClient::new_with_proxy(mode)?);
        *guard = Some(Arc::clone(&created));
        Ok(created)
    }

    /// Construct a `CloudBackend` backed by this pool's shared `Arc<HttpClient>`.
    pub fn backend(
        &self,
        base_url: &str,
        model: &str,
        api_key: &str,
        timeout_secs: u32,
    ) -> Result<CloudBackend, TranslationError> {
        let client = self.client().map_err(TranslationError::Other)?;
        CloudBackend::new_with_client(base_url, model, api_key, timeout_secs, client)
    }

    /// Construct a `CloudBackend` from validated [`CloudSettings`], inheriting options such as
    /// `suppress_thinking`.
    pub fn backend_with_settings(
        &self,
        settings: &CloudSettings,
        timeout_secs: u32,
    ) -> Result<CloudBackend, TranslationError> {
        self.backend(&settings.base_url, &settings.model, &settings.api_key, timeout_secs)
            .map(|b| b.with_suppress_thinking(settings.suppress_thinking))
    }
}

pub struct CloudBackend {
    client: Arc<HttpClient>,
    base_url: String,
    url: ParsedUrl,
    model: String,
    api_key: String,
    cumulative_stream: bool,
    suppress_thinking: bool,
    on_thinking: Option<Arc<dyn Fn() + Send + Sync>>,
    cancel_token: Option<CancelToken>,
    timeout_ms: u32,
}

/// Alias for [`CloudBackend`] representing an OpenAI-compatible cloud Chat Completions client.
pub type CloudClient = CloudBackend;

impl CloudBackend {
    pub fn new(
        base_url: &str,
        model: &str,
        api_key: &str,
        timeout_secs: u32,
    ) -> Result<Self, TranslationError> {
        Self::new_with_proxy(base_url, model, api_key, timeout_secs, ProxyMode::Auto)
    }

    pub fn new_with_proxy(
        base_url: &str,
        model: &str,
        api_key: &str,
        timeout_secs: u32,
        proxy_mode: ProxyMode,
    ) -> Result<Self, TranslationError> {
        let client =
            Arc::new(HttpClient::new_with_proxy(proxy_mode).map_err(TranslationError::Other)?);
        Self::new_with_client(base_url, model, api_key, timeout_secs, client)
    }

    pub fn new_with_client(
        base_url: &str,
        model: &str,
        api_key: &str,
        timeout_secs: u32,
        client: Arc<HttpClient>,
    ) -> Result<Self, TranslationError> {
        let settings = validate_cloud_settings(&CloudSettings {
            base_url: base_url.to_string(),
            model: model.to_string(),
            api_key: api_key.to_string(),
            ..Default::default()
        })
        .map_err(TranslationError::Other)?;
        let full_url = cloud_completion_url(&settings.base_url).map_err(TranslationError::Other)?;
        let url = ParsedUrl::parse(&full_url).map_err(TranslationError::Other)?;
        let cumulative_stream = is_cumulative_stream_model(&settings.model);
        Ok(Self {
            client,
            base_url: settings.base_url,
            url,
            model: settings.model,
            api_key: settings.api_key,
            cumulative_stream,
            suppress_thinking: false,
            on_thinking: None,
            cancel_token: None,
            timeout_ms: timeout_secs.saturating_mul(1000).max(5000),
        })
    }

    /// Configure whether to inject thinking-suppression parameters for compatible hybrid
    /// reasoning models (automatically stripped and retried on HTTP 400/422 if unsupported).
    pub fn with_suppress_thinking(mut self, suppress: bool) -> Self {
        self.suppress_thinking = suppress;
        self
    }

    /// Attach a throttled callback fired when a reasoning model streams `reasoning_content`
    /// or `<think>` tokens before visible translation output begins.
    pub fn with_thinking_callback(mut self, cb: Arc<dyn Fn() + Send + Sync>) -> Self {
        self.on_thinking = Some(cb);
        self
    }

    /// Attach an event-driven [`CancelToken`] for `<0.05ms` per-request WinHTTP abort
    /// without spawning polling watcher threads or aborting sibling requests.
    pub fn with_cancel_token(mut self, token: CancelToken) -> Self {
        self.cancel_token = Some(token);
        self
    }

    pub fn http_client(&self) -> &Arc<HttpClient> {
        &self.client
    }

    /// Immediately abort all active WinHTTP requests on this backend's client (`<1ms`).
    pub fn abort_active_requests(&self) {
        self.client.abort_active_requests();
    }

    pub fn is_cumulative_stream(&self) -> bool {
        self.cumulative_stream
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    /// Returns `true` when this cloud client's model should use direct Vision-LLM under `mode`.
    pub fn supports_vision(&self, mode: VisionMode) -> bool {
        should_use_vision(mode, &self.model)
    }

    pub fn test_connection(&self, cancel: Option<&AtomicBool>) -> Result<(), TranslationError> {
        self.complete_instruction("Reply with OK.", 0.0, cancel, None)?;
        Ok(())
    }

    /// Stream direct multimodal screenshot translation over OpenAI-compatible Chat Completions
    /// (`messages` with system prompt + user `[text, image_url]` content array), reusing SSE
    /// streaming, cancellation, 16 MiB frame budget, 429/5xx retries, and timeout handling.
    ///
    /// Returns `Err(TranslationError::VisionUnsupported(_))` when the remote endpoint rejects
    /// `image_url` / multimodal inputs with HTTP 400/422 so callers can seamlessly fall back to OCR.
    pub fn stream_translate_image(
        &self,
        png_bytes: &[u8],
        target: &str,
        tone: Option<&str>,
        glossary: Option<&Glossary>,
        cancel: Option<&AtomicBool>,
        on_partial: Option<&mut dyn FnMut(&str)>,
    ) -> Result<String, TranslationError> {
        check_cancelled(cancel)?;
        let messages = build_vision_messages(png_bytes, target, tone, glossary)?;
        let temp = if glossary.is_some_and(|g| !g.entries.is_empty()) {
            0.0
        } else {
            0.2
        };
        self.complete_chat_messages(messages, temp, true, true, cancel, on_partial)
    }

    /// Non-streaming multimodal screenshot translation over OpenAI-compatible Chat Completions.
    pub fn translate_image(
        &self,
        png_bytes: &[u8],
        target: &str,
        tone: Option<&str>,
        glossary: Option<&Glossary>,
        cancel: Option<&AtomicBool>,
    ) -> Result<String, TranslationError> {
        check_cancelled(cancel)?;
        let messages = build_vision_messages(png_bytes, target, tone, glossary)?;
        let temp = if glossary.is_some_and(|g| !g.entries.is_empty()) {
            0.0
        } else {
            0.2
        };
        self.complete_chat_messages(messages, temp, false, true, cancel, None)
    }

    /// Multimodal LaTeX formula recognition fallback via a vision-capable cloud LLM.
    pub fn recognize_formula_image(
        &self,
        png_bytes: &[u8],
        cancel: Option<&AtomicBool>,
    ) -> Result<String, TranslationError> {
        check_cancelled(cancel)?;
        let messages = build_formula_vision_messages(png_bytes)?;
        self.complete_chat_messages(messages, 0.0, false, true, cancel, None)
    }

    #[allow(clippy::too_many_arguments)]
    fn complete_chat_messages(
        &self,
        messages: serde_json::Value,
        temperature: f32,
        stream_initially: bool,
        is_vision_request: bool,
        cancel: Option<&AtomicBool>,
        on_partial: Option<&mut dyn FnMut(&str)>,
    ) -> Result<String, TranslationError> {
        self.complete_chat_messages_with_options(
            messages,
            temperature,
            stream_initially,
            is_vision_request,
            None,
            cancel,
            on_partial,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn complete_chat_messages_with_options(
        &self,
        messages: serde_json::Value,
        temperature: f32,
        stream_initially: bool,
        is_vision_request: bool,
        translation_options: Option<serde_json::Value>,
        cancel: Option<&AtomicBool>,
        mut on_partial: Option<&mut dyn FnMut(&str)>,
    ) -> Result<String, TranslationError> {
        let cached_caps = get_endpoint_caps(&self.base_url, &self.model);
        let mut use_stream = stream_initially && !cached_caps.contains(EndpointCaps::NO_STREAM);
        let mut include_temperature =
            temperature.is_finite() && !cached_caps.contains(EndpointCaps::NO_TEMPERATURE);
        let mut active_translation_opts = translation_options;
        if cached_caps.contains(EndpointCaps::NO_DOMAINS) {
            if let Some(serde_json::Value::Object(ref mut map)) = active_translation_opts {
                map.remove("domains");
            }
        }
        let mut active_thinking_param = if self.suppress_thinking
            && active_translation_opts.is_none()
            && !cached_caps.contains(EndpointCaps::NO_THINKING)
        {
            thinking_suppression_param(&self.base_url, &self.model)
        } else {
            None
        };
        let rounded_temp = if temperature.is_finite() {
            let clamped = temperature.clamp(0.0, 2.0) as f64;
            (clamped * 100.0).round() / 100.0
        } else {
            0.0
        };
        #[derive(Serialize)]
        struct ThinkingDisableObj<'a> {
            #[serde(rename = "type")]
            kind: &'a str,
        }
        #[derive(Serialize)]
        struct ChatCompletionRequest<'a> {
            model: &'a str,
            messages: &'a serde_json::Value,
            stream: bool,
            #[serde(skip_serializing_if = "Option::is_none")]
            temperature: Option<f64>,
            #[serde(skip_serializing_if = "Option::is_none")]
            translation_options: Option<&'a serde_json::Value>,
            #[serde(skip_serializing_if = "Option::is_none")]
            enable_thinking: Option<bool>,
            #[serde(skip_serializing_if = "Option::is_none")]
            thinking: Option<ThinkingDisableObj<'a>>,
            #[serde(skip_serializing_if = "Option::is_none")]
            reasoning_effort: Option<&'a str>,
        }

        let make_payload = |stream: bool,
                            with_temp: bool,
                            opts: Option<&serde_json::Value>,
                            think_param: Option<&ThinkingSuppressionParam>| {
            let (enable_thinking, thinking, reasoning_effort) = match think_param {
                Some(ThinkingSuppressionParam::EnableThinkingFalse) => (Some(false), None, None),
                Some(ThinkingSuppressionParam::ThinkingDisabled) => {
                    (None, Some(ThinkingDisableObj { kind: "disabled" }), None)
                }
                Some(ThinkingSuppressionParam::ReasoningEffort(effort)) => {
                    (None, None, Some(*effort))
                }
                None => (None, None, None),
            };
            let req = ChatCompletionRequest {
                model: &self.model,
                messages: &messages,
                stream,
                temperature: if with_temp && rounded_temp.is_finite() {
                    Some(rounded_temp)
                } else {
                    None
                },
                translation_options: opts,
                enable_thinking,
                thinking,
                reasoning_effort,
            };
            serde_json::to_vec(&req).unwrap()
        };

        let mut retried_no_temp = !include_temperature;
        let mut retried_no_stream = !use_stream;
        let mut retried_no_domains = cached_caps.contains(EndpointCaps::NO_DOMAINS);
        let mut retried_no_thinking = active_thinking_param.is_none();
        let outcome = loop {
            let has_trans_opts = active_translation_opts.is_some();
            let has_thinking_param = active_thinking_param.is_some();
            let payload = make_payload(
                use_stream,
                include_temperature,
                active_translation_opts.as_ref(),
                active_thinking_param.as_ref(),
            );
            let partial_arg: Option<&mut dyn FnMut(&str)> = if use_stream {
                match on_partial {
                    Some(ref mut f) => Some(*f),
                    None => None,
                }
            } else {
                None
            };
            match self.post_chat(
                &payload,
                use_stream,
                include_temperature,
                is_vision_request,
                has_trans_opts,
                has_thinking_param,
                cancel,
                partial_arg,
            ) {
                Ok(v) => break v,
                Err(CloudPostError::ThinkingParamUnsupported) if !retried_no_thinking => {
                    retried_no_thinking = true;
                    active_thinking_param = None;
                    mark_endpoint_cap(&self.base_url, &self.model, EndpointCaps::NO_THINKING);
                }
                Err(CloudPostError::TemperatureUnsupported) if !retried_no_temp => {
                    retried_no_temp = true;
                    include_temperature = false;
                    mark_endpoint_cap(&self.base_url, &self.model, EndpointCaps::NO_TEMPERATURE);
                }
                Err(CloudPostError::TranslationOptionsUnsupported) => {
                    let stripped_domains = if !retried_no_domains {
                        if let Some(serde_json::Value::Object(ref mut map)) =
                            active_translation_opts
                        {
                            map.remove("domains").is_some()
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if stripped_domains {
                        retried_no_domains = true;
                        mark_endpoint_cap(&self.base_url, &self.model, EndpointCaps::NO_DOMAINS);
                    } else {
                        mark_endpoint_cap(
                            &self.base_url,
                            &self.model,
                            EndpointCaps::NO_TRANSLATION_OPTIONS,
                        );
                        return Err(TranslationError::Other(
                            "__TRANSLATION_OPTIONS_UNSUPPORTED__".into(),
                        ));
                    }
                }
                Err(CloudPostError::StreamingUnavailable) if !retried_no_stream => {
                    retried_no_stream = true;
                    use_stream = false;
                    mark_endpoint_cap(&self.base_url, &self.model, EndpointCaps::NO_STREAM);
                }
                Err(CloudPostError::Translation(t)) => return Err(t),
                Err(_) => return Err(TranslationError::Other("云端 API 未接受请求。".into())),
            }
        };

        match outcome.finish_reason.as_deref() {
            Some("length") => {
                return Err(TranslationError::Limit(
                    "云端模型达到单次输出上限，请缩短原文后重试。".into(),
                ))
            }
            Some("content_filter") => {
                return Err(TranslationError::Other(
                    "云端模型未返回译文，服务限制了本次请求。".into(),
                ))
            }
            _ => {}
        }
        if outcome.content.is_empty() {
            return Err(if outcome.has_reasoning {
                TranslationError::Content(REASONING_ONLY_EMPTY_ERROR.into())
            } else {
                TranslationError::Content("云端模型未返回可用的译文。".into())
            });
        }
        clean_translation_text(&outcome.content).map_err(|_| {
            if outcome.has_reasoning {
                TranslationError::Content(REASONING_ONLY_EMPTY_ERROR.into())
            } else {
                TranslationError::Content("云端模型未返回可用的译文。".into())
            }
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn post_chat(
        &self,
        body: &[u8],
        stream_requested: bool,
        include_temperature: bool,
        is_vision_request: bool,
        has_translation_options: bool,
        has_thinking_param: bool,
        cancel: Option<&AtomicBool>,
        mut on_partial: Option<&mut dyn FnMut(&str)>,
    ) -> Result<ChatCompletionOutcome, CloudPostError> {
        let accept = if stream_requested {
            "text/event-stream"
        } else {
            "application/json"
        };
        let mut headers = vec![
            ("Content-Type", "application/json".to_string()),
            ("Accept", accept.to_string()),
        ];
        if stream_requested {
            // Prevent proxy/gateway gzip buffering from stalling real-time SSE token delivery.
            headers.push(("Accept-Encoding", "identity".to_string()));
        }
        if !self.api_key.is_empty() {
            headers.push(("Authorization", format!("Bearer {}", self.api_key)));
        }

        for retry_attempt in 0..=MAX_TRANSIENT_RETRIES {
            check_cancelled(cancel).map_err(CloudPostError::Translation)?;
            if self
                .cancel_token
                .as_ref()
                .is_some_and(CancelToken::is_cancelled)
            {
                return Err(CloudPostError::Translation(TranslationError::Cancelled));
            }

            let mut resp = if let Some(ref tok) = self.cancel_token {
                self.client
                    .post_stream_with_token(&self.url, &headers, body, self.timeout_ms, Some(tok))
                    .map_err(|e| CloudPostError::Translation(map_http_error(e)))?
            } else {
                self.client
                    .post_stream(&self.url, &headers, body, self.timeout_ms, cancel)
                    .map_err(|e| CloudPostError::Translation(map_http_error(e)))?
            };

            check_cancelled(cancel).map_err(CloudPostError::Translation)?;
            if self
                .cancel_token
                .as_ref()
                .is_some_and(CancelToken::is_cancelled)
            {
                return Err(CloudPostError::Translation(TranslationError::Cancelled));
            }
            if resp.status != 200 {
                let err_cancel = if self.cancel_token.is_some() {
                    None
                } else {
                    cancel
                };
                let err_raw = resp
                    .read_bounded(MAX_ERROR_BODY_BYTES, err_cancel)
                    .unwrap_or_default();
                check_cancelled(cancel).map_err(CloudPostError::Translation)?;
                if self
                    .cancel_token
                    .as_ref()
                    .is_some_and(CancelToken::is_cancelled)
                {
                    return Err(CloudPostError::Translation(TranslationError::Cancelled));
                }
                let err_info = extract_api_error_info(&err_raw);
                let fallback_raw_text = if err_info.message.is_none() {
                    std::str::from_utf8(&err_raw)
                        .ok()
                        .and_then(sanitize_error_detail)
                } else {
                    None
                };
                let effective_msg = err_info
                    .message
                    .as_deref()
                    .or(fallback_raw_text.as_deref());

                if matches!(resp.status, 429 | 502 | 503 | 504)
                    && retry_attempt < MAX_TRANSIENT_RETRIES
                {
                    let retry_after_header = resp.retry_after.as_deref();
                    let delay = compute_retry_delay_with_fallback(
                        retry_attempt,
                        retry_after_header,
                        err_info.retry_after_secs,
                        now_unix_secs(),
                    );
                    if let Some(ref tok) = self.cancel_token {
                        if tok.wait_timeout(delay) {
                            return Err(CloudPostError::Translation(TranslationError::Cancelled));
                        }
                    } else {
                        sleep_with_cancel(delay, cancel).map_err(CloudPostError::Translation)?;
                    }
                    continue;
                }

                if resp.status == 413
                    || (matches!(resp.status, 400 | 422)
                        && is_context_length_error(err_info.code.as_deref(), effective_msg))
                {
                    return Err(CloudPostError::Translation(TranslationError::Limit(
                        format_context_limit_error(effective_msg),
                    )));
                }

                if has_thinking_param
                    && matches!(resp.status, 400 | 422)
                    && is_thinking_param_rejected_error(
                        err_info.code.as_deref(),
                        err_info.param.as_deref(),
                        effective_msg,
                    )
                {
                    return Err(CloudPostError::ThinkingParamUnsupported);
                }

                if include_temperature
                    && matches!(resp.status, 400 | 422)
                    && is_temperature_rejected_error(
                        err_info.code.as_deref(),
                        err_info.param.as_deref(),
                        effective_msg,
                    )
                {
                    return Err(CloudPostError::TemperatureUnsupported);
                }

                if has_translation_options
                    && matches!(resp.status, 400 | 422)
                    && is_translation_options_rejected_error(
                        err_info.code.as_deref(),
                        err_info.param.as_deref(),
                        effective_msg,
                    )
                {
                    return Err(CloudPostError::TranslationOptionsUnsupported);
                }

                if is_vision_request
                    && matches!(resp.status, 400 | 422)
                    && is_vision_unsupported_error(
                        err_info.code.as_deref(),
                        err_info.param.as_deref(),
                        effective_msg,
                    )
                {
                    return Err(CloudPostError::Translation(
                        TranslationError::VisionUnsupported(format_vision_unsupported_error(
                            effective_msg,
                        )),
                    ));
                }

                // Conservative safety net: if an optional thinking-suppression field was injected
                // and a strict third-party gateway returned 400/422 with a generic body, strip it
                // and retry before assuming streaming failed or surfacing an error.
                if has_thinking_param && matches!(resp.status, 400 | 422) {
                    return Err(CloudPostError::ThinkingParamUnsupported);
                }

                if stream_requested && matches!(resp.status, 400 | 422 | 501) {
                    return Err(CloudPostError::StreamingUnavailable);
                }

                return Err(CloudPostError::Translation(TranslationError::Other(
                    status_error_with_detail(resp.status, effective_msg),
                )));
            }

            let media = resp
                .content_type
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            if stream_requested && media == "text/event-stream" {
                let partial_arg: Option<&mut dyn FnMut(&str)> = match on_partial {
                    Some(ref mut f) => Some(*f),
                    None => None,
                };
                let max_bytes = if self.cumulative_stream {
                    MAX_CUMULATIVE_STREAM_BYTES
                } else {
                    MAX_SSE_WIRE_BYTES
                };
                let thinking_cb: Option<&dyn Fn()> =
                    self.on_thinking.as_ref().map(|cb| cb.as_ref() as &dyn Fn());
                let outcome = if let Some(ref tok) = self.cancel_token {
                    resp.with_cancel_token(Some(tok), |stream| {
                        read_chat_stream_raw(
                            stream,
                            cancel,
                            partial_arg,
                            thinking_cb,
                            self.cumulative_stream,
                            max_bytes,
                        )
                    })
                    .map_err(CloudPostError::Translation)?
                } else {
                    resp.with_cancel_watcher(cancel, |stream| {
                        read_chat_stream_raw(
                            stream,
                            cancel,
                            partial_arg,
                            thinking_cb,
                            self.cumulative_stream,
                            max_bytes,
                        )
                    })
                    .map_err(CloudPostError::Translation)?
                };
                return Ok(outcome);
            }

            let body_cancel = if self.cancel_token.is_some() {
                None
            } else {
                cancel
            };
            let raw = resp
                .read_bounded(MAX_RESPONSE_BYTES, body_cancel)
                .map_err(|e| CloudPostError::Translation(map_http_error(e)))?;
            check_cancelled(cancel).map_err(CloudPostError::Translation)?;
            if self
                .cancel_token
                .as_ref()
                .is_some_and(CancelToken::is_cancelled)
            {
                return Err(CloudPostError::Translation(TranslationError::Cancelled));
            }
            let data: serde_json::Value = serde_json::from_slice(&raw).map_err(|_| {
                CloudPostError::Translation(TranslationError::Other(
                    "云端 API 返回了无法读取的响应。".into(),
                ))
            })?;
            if !data.is_object() {
                return Err(CloudPostError::Translation(TranslationError::Other(
                    "云端 API 未完成请求，请检查模型配置后重试。".into(),
                )));
            }
            if data.get("error").is_some() {
                let info = extract_api_error_info(&raw);
                if is_context_length_error(info.code.as_deref(), info.message.as_deref()) {
                    return Err(CloudPostError::Translation(TranslationError::Limit(
                        format_context_limit_error(info.message.as_deref()),
                    )));
                }
                if is_vision_request
                    && is_vision_unsupported_error(
                        info.code.as_deref(),
                        info.param.as_deref(),
                        info.message.as_deref(),
                    )
                {
                    return Err(CloudPostError::Translation(
                        TranslationError::VisionUnsupported(format_vision_unsupported_error(
                            info.message.as_deref(),
                        )),
                    ));
                }
                let msg = match info.message {
                    Some(detail) => format!("云端 API 未完成请求：{detail}"),
                    None => "云端 API 未完成请求，请检查模型配置后重试。".into(),
                };
                return Err(CloudPostError::Translation(TranslationError::Other(msg)));
            }
            return parse_non_streaming_outcome(&data).map_err(CloudPostError::Translation);
        }

        Err(CloudPostError::Translation(TranslationError::Other(
            "云端 API 暂时不可用，请稍后重试。".into(),
        )))
    }
}

fn build_image_messages(
    image_bytes: &[u8],
    system_prompt: &str,
    user_text: &str,
) -> Result<serde_json::Value, TranslationError> {
    let mime = if image_bytes.len() >= PNG_SIGNATURE.len()
        && image_bytes.starts_with(&PNG_SIGNATURE)
    {
        "image/png"
    } else if image_bytes.len() >= 3 && image_bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "image/jpeg"
    } else {
        return Err(TranslationError::Other("无效的 PNG 图片数据。".into()));
    };
    if image_bytes.len() > MAX_VISION_PNG_BYTES {
        return Err(TranslationError::Limit(
            "截图体积过大（超过 20 MB），请缩小框选区域后重试。".into(),
        ));
    }
    let data_uri = encode_image_data_uri(image_bytes, mime);
    Ok(serde_json::json!([
        {
            "role": "system",
            "content": system_prompt,
        },
        {
            "role": "user",
            "content": [
                {
                    "type": "text",
                    "text": user_text,
                },
                {
                    "type": "image_url",
                    "image_url": {
                        "url": data_uri,
                        "detail": "auto",
                    }
                }
            ]
        }
    ]))
}

fn build_vision_messages(
    png_bytes: &[u8],
    target: &str,
    tone: Option<&str>,
    glossary: Option<&Glossary>,
) -> Result<serde_json::Value, TranslationError> {
    let (system_prompt, user_text) = build_vision_prompts(target, tone, glossary)?;
    build_image_messages(png_bytes, &system_prompt, &user_text)
}

fn build_formula_vision_messages(png_bytes: &[u8]) -> Result<serde_json::Value, TranslationError> {
    build_image_messages(
        png_bytes,
        "你是精准的数学公式 OCR 引擎。请将截图中的数学公式、矩阵、化学式或含公式文本精确识别为标准 LaTeX。只输出 LaTeX 内容本身，不要添加解释、寒暄或多余 Markdown 代码块包裹。",
        "请精确识别截图中的数学公式并直接输出 LaTeX。",
    )
}

const REASONING_ONLY_EMPTY_ERROR: &str =
    "思考模型在推理阶段耗尽输出，未生成译文；请开启「极速翻译（抑制思考链）」或缩短原文后重试。";

fn message_has_reasoning(message: &serde_json::Map<String, serde_json::Value>) -> bool {
    for key in ["reasoning_content", "reasoning"] {
        if message
            .get(key)
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.trim().is_empty())
        {
            return true;
        }
    }
    false
}

fn extract_message_content(message: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    match message.get("content") {
        Some(serde_json::Value::String(s)) => (!s.is_empty()).then(|| s.clone()),
        Some(serde_json::Value::Array(parts)) => {
            let mut out = String::new();
            for part in parts {
                if let Some(text) = part.get("text").and_then(|v| v.as_str()) {
                    out.push_str(text);
                }
            }
            (!out.is_empty()).then_some(out)
        }
        _ => None,
    }
}

struct ChatCompletionOutcome {
    content: String,
    finish_reason: Option<String>,
    has_reasoning: bool,
}

impl ChatCompletionOutcome {
    fn into_compat_json(self) -> serde_json::Value {
        let finish_val = match self.finish_reason {
            Some(r) => serde_json::Value::String(r),
            None => serde_json::Value::Null,
        };
        serde_json::json!({
            "choices": [{
                "message": { "content": self.content },
                "finish_reason": finish_val,
            }]
        })
    }
}

fn parse_non_streaming_outcome(
    response: &serde_json::Value,
) -> Result<ChatCompletionOutcome, TranslationError> {
    let choice = response
        .get("choices")
        .and_then(|v| v.as_array())
        .and_then(|arr| arr.first())
        .and_then(|v| v.as_object())
        .ok_or_else(|| {
            TranslationError::Other(
                "云端 API 返回了不兼容的响应。请检查 API 地址和模型名称。".into(),
            )
        })?;
    let finish_reason = choice
        .get("finish_reason")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    if matches!(finish_reason.as_deref(), Some("length" | "content_filter")) {
        return Ok(ChatCompletionOutcome {
            content: String::new(),
            finish_reason,
            has_reasoning: false,
        });
    }
    let message = choice
        .get("message")
        .and_then(|v| v.as_object())
        .ok_or_else(|| TranslationError::Other("云端模型未返回可用的译文。".into()))?;
    if message
        .get("refusal")
        .is_some_and(|v| !v.is_null() && v.as_str() != Some(""))
    {
        return Err(TranslationError::Other("云端模型未返回可用的译文。".into()));
    }
    let has_reasoning = message_has_reasoning(message);
    let content = extract_message_content(message).unwrap_or_default();
    Ok(ChatCompletionOutcome {
        content,
        finish_reason,
        has_reasoning,
    })
}

enum CloudPostError {
    StreamingUnavailable,
    TemperatureUnsupported,
    TranslationOptionsUnsupported,
    ThinkingParamUnsupported,
    Translation(TranslationError),
}

fn is_standard_translation_template(template: Option<&str>) -> bool {
    match template {
        None => true,
        Some(t) => t.contains("将以下文本翻译为{target_language}"),
    }
}

fn qwen_mt_domains_hint(template: Option<&str>, hints: &str) -> Option<String> {
    let mut parts: Vec<&'static str> = Vec::new();
    if let Some(tpl) = template {
        if let Some(g) = TranslationTone::Academic.guidance() {
            if tpl.contains(g) {
                parts.push("Academic paper style, formal and precise terminology.");
            }
        }
        if let Some(g) = TranslationTone::Technical.guidance() {
            if tpl.contains(g) {
                parts.push(
                    "Technical documentation style; preserve APIs, commands, LaTeX math, and technical terms.",
                );
            }
        }
        if let Some(g) = TranslationTone::Concise.guidance() {
            if tpl.contains(g) {
                parts.push("Natural, concise everyday language.");
            }
        }
    }
    if !hints.is_empty() {
        parts.push("Preserve all placeholder tokens like ⟦...⟧ verbatim.");
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" "))
    }
}

impl TranslationEngine for CloudBackend {
    fn is_cloud_concurrent(&self) -> bool {
        true
    }

    fn complete_instruction(
        &self,
        instruction: &str,
        temperature: f32,
        cancel: Option<&AtomicBool>,
        on_partial: Option<&mut dyn FnMut(&str)>,
    ) -> Result<String, TranslationError> {
        let messages = serde_json::json!([{"role": "user", "content": instruction}]);
        let stream_initially = on_partial.is_some();
        self.complete_chat_messages(
            messages,
            temperature,
            stream_initially,
            false,
            cancel,
            on_partial,
        )
    }

    fn translate_plain(
        &self,
        text: &str,
        target: &str,
        template: Option<&str>,
        hints: &str,
        cancel: Option<&AtomicBool>,
        mut on_partial: Option<&mut dyn FnMut(&str)>,
    ) -> Result<String, TranslationError> {
        let source = validated_source(text)?;
        let code = resolve_target(source, target).map_err(TranslationError::Other)?;
        let target_name = language_label(&code).unwrap_or("简体中文");

        // Alibaba Qwen-MT (`qwen-mt-plus`/`turbo`/`flash`/`lite`) is a dedicated machine
        // translation model that expects raw source text in `messages[0].content` alongside
        // `translation_options: { source_lang: "auto", target_lang: "<English name>" }`.
        // Wrapping source text in Chinese prompt prose without `translation_options` confuses
        // Qwen-MT's language detector (e.g. translating Spanish prose into English instead of Chinese).
        if is_qwen_mt_model(&self.model)
            && is_standard_translation_template(template)
            && !get_endpoint_caps(&self.base_url, &self.model)
                .contains(EndpointCaps::NO_TRANSLATION_OPTIONS)
        {
            if let Some(qwen_target) = qwen_mt_language_name(&code) {
                let mut opts = serde_json::Map::new();
                opts.insert("source_lang".into(), serde_json::Value::String("auto".into()));
                opts.insert(
                    "target_lang".into(),
                    serde_json::Value::String(qwen_target.into()),
                );
                if let Some(domains) = qwen_mt_domains_hint(template, hints) {
                    opts.insert("domains".into(), serde_json::Value::String(domains));
                }
                let messages = serde_json::json!([{"role": "user", "content": source}]);
                let temp = if hints.is_empty() { 0.7 } else { 0.0 };
                let stream_initially = on_partial.is_some();
                let first_partial: Option<&mut dyn FnMut(&str)> = match on_partial {
                    Some(ref mut f) => Some(*f),
                    None => None,
                };
                match self.complete_chat_messages_with_options(
                    messages,
                    temp,
                    stream_initially,
                    false,
                    Some(serde_json::Value::Object(opts)),
                    cancel,
                    first_partial,
                ) {
                    Ok(translated) => {
                        if !looks_like_wrong_target_language(source, &translated, &code) {
                            return Ok(translated);
                        }
                        // Third-party gateway may have silently stripped `translation_options`:
                        // retry once with explicit prompt instruction while still attaching minimal
                        // `translation_options` as belt-and-suspenders.
                        let fallback_inst =
                            build_instruction(source, target_name, None, hints, false);
                        let min_opts = serde_json::json!({
                            "source_lang": "auto",
                            "target_lang": qwen_target,
                        });
                        if let Ok(retried) = self.complete_chat_messages_with_options(
                            serde_json::json!([{"role": "user", "content": fallback_inst}]),
                            0.0,
                            false,
                            false,
                            Some(min_opts),
                            cancel,
                            None,
                        ) {
                            if !looks_like_wrong_target_language(source, &retried, &code) {
                                if let Some(ref mut cb) = on_partial {
                                    cb(&retried);
                                }
                                return Ok(retried);
                            }
                        }
                        return Ok(translated);
                    }
                    Err(TranslationError::Other(ref msg))
                        if msg == "__TRANSLATION_OPTIONS_UNSUPPORTED__" =>
                    {
                        // Gateway explicitly rejected `translation_options`; fall through to standard prompt.
                    }
                    Err(e) => return Err(e),
                }
            }
        }

        let instruction = build_instruction(source, target_name, template, hints, false);
        let temp = if hints.is_empty() { 0.7 } else { 0.0 };
        self.complete_instruction(&instruction, temp, cancel, on_partial)
    }

    fn supports_vision(&self, mode: VisionMode) -> bool {
        CloudBackend::supports_vision(self, mode)
    }

    fn stream_translate_image(
        &self,
        png_bytes: &[u8],
        target: &str,
        tone: Option<&str>,
        glossary: Option<&Glossary>,
        cancel: Option<&AtomicBool>,
        on_partial: Option<&mut dyn FnMut(&str)>,
    ) -> Result<String, TranslationError> {
        CloudBackend::stream_translate_image(
            self, png_bytes, target, tone, glossary, cancel, on_partial,
        )
    }
}

enum SseEventOutcome {
    Continue,
    Done,
    Finished(ChatCompletionOutcome),
}

fn drain_seq<'de, A: SeqAccess<'de>>(mut seq: A) -> Result<(), A::Error> {
    while seq.next_element::<IgnoredAny>()?.is_some() {}
    Ok(())
}

fn drain_map<'de, A: MapAccess<'de>>(mut map: A) -> Result<(), A::Error> {
    while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
    Ok(())
}

macro_rules! sse_other_as {
    ($val:expr; $($kind:ident),+) => {
        $(sse_other_as!(@arm $val, $kind);)+
    };
    (@arm $val:expr, unit) => {
        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> { Ok($val) }
        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> { Ok($val) }
    };
    (@arm $val:expr, scalar) => {
        fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> { Ok($val) }
        fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> { Ok($val) }
        fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> { Ok($val) }
        fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> { Ok($val) }
    };
    (@arm $val:expr, str) => {
        fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> { Ok($val) }
    };
    (@arm $val:expr, seq) => {
        fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
            drain_seq(seq)?;
            Ok($val)
        }
    };
    (@arm $val:expr, map) => {
        fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
            drain_map(map)?;
            Ok($val)
        }
    };
}

#[derive(Default)]
enum SseContentField<'a> {
    #[default]
    Null,
    Text(Cow<'a, str>),
    Invalid,
}

impl<'de> Deserialize<'de> for SseContentField<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ContentVisitor;
        impl<'de> Visitor<'de> for ContentVisitor {
            type Value = SseContentField<'de>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("string or null")
            }
            sse_other_as!(SseContentField::Null; unit);
            sse_other_as!(SseContentField::Invalid; scalar, seq, map);
            fn visit_borrowed_str<E: de::Error>(self, v: &'de str) -> Result<Self::Value, E> {
                Ok(SseContentField::Text(Cow::Borrowed(v)))
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(SseContentField::Text(Cow::Owned(v.to_owned())))
            }
            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(SseContentField::Text(Cow::Owned(v)))
            }
        }
        deserializer.deserialize_any(ContentVisitor)
    }
}

#[derive(Default)]
enum SseRefusalField {
    #[default]
    None,
    Refused,
}

impl<'de> Deserialize<'de> for SseRefusalField {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct RefusalVisitor;
        impl<'de> Visitor<'de> for RefusalVisitor {
            type Value = SseRefusalField;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("refusal string or null")
            }
            sse_other_as!(SseRefusalField::None; unit);
            sse_other_as!(SseRefusalField::Refused; scalar, seq, map);
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(if v.is_empty() {
                    SseRefusalField::None
                } else {
                    SseRefusalField::Refused
                })
            }
        }
        deserializer.deserialize_any(RefusalVisitor)
    }
}

#[derive(Default)]
struct SseDelta<'a> {
    content: SseContentField<'a>,
    reasoning_content: SseContentField<'a>,
    refusal: SseRefusalField,
}

#[derive(Default)]
enum SseDeltaField<'a> {
    #[default]
    Null,
    Obj(SseDelta<'a>),
    Invalid,
}

impl<'de> Deserialize<'de> for SseDeltaField<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct DeltaVisitor;
        impl<'de> Visitor<'de> for DeltaVisitor {
            type Value = SseDeltaField<'de>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("delta object or null")
            }
            sse_other_as!(SseDeltaField::Null; unit);
            sse_other_as!(SseDeltaField::Invalid; scalar, str, seq);
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut delta = SseDelta::default();
                while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                    match key.as_ref() {
                        "content" => delta.content = map.next_value()?,
                        "reasoning_content" | "reasoning" => {
                            let val: SseContentField<'de> = map.next_value()?;
                            if matches!(val, SseContentField::Text(ref t) if !t.is_empty()) {
                                delta.reasoning_content = val;
                            }
                        }
                        "refusal" => delta.refusal = map.next_value()?,
                        _ => {
                            let _: IgnoredAny = map.next_value()?;
                        }
                    }
                }
                Ok(SseDeltaField::Obj(delta))
            }
        }
        deserializer.deserialize_any(DeltaVisitor)
    }
}

#[derive(Default)]
enum SseFinishReason<'a> {
    #[default]
    Null,
    Present(Cow<'a, str>),
    OtherNonNull,
}

impl<'de> Deserialize<'de> for SseFinishReason<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FinishVisitor;
        impl<'de> Visitor<'de> for FinishVisitor {
            type Value = SseFinishReason<'de>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("finish_reason string or null")
            }
            sse_other_as!(SseFinishReason::Null; unit);
            sse_other_as!(SseFinishReason::OtherNonNull; scalar, seq, map);
            fn visit_borrowed_str<E: de::Error>(self, v: &'de str) -> Result<Self::Value, E> {
                Ok(SseFinishReason::Present(Cow::Borrowed(v)))
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(SseFinishReason::Present(Cow::Owned(v.to_owned())))
            }
            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(SseFinishReason::Present(Cow::Owned(v)))
            }
        }
        deserializer.deserialize_any(FinishVisitor)
    }
}

struct SseChoice<'a> {
    delta: SseDeltaField<'a>,
    finish_reason: SseFinishReason<'a>,
}

enum SseChoiceItem<'a> {
    Obj(SseChoice<'a>),
    NotObject,
}

impl<'de> Deserialize<'de> for SseChoiceItem<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ChoiceVisitor;
        impl<'de> Visitor<'de> for ChoiceVisitor {
            type Value = SseChoiceItem<'de>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("choice object")
            }
            sse_other_as!(SseChoiceItem::NotObject; unit, scalar, str, seq);
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut delta = SseDeltaField::Null;
                let mut finish_reason = SseFinishReason::Null;
                while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                    match key.as_ref() {
                        "delta" => delta = map.next_value()?,
                        "finish_reason" => finish_reason = map.next_value()?,
                        _ => {
                            let _: IgnoredAny = map.next_value()?;
                        }
                    }
                }
                Ok(SseChoiceItem::Obj(SseChoice {
                    delta,
                    finish_reason,
                }))
            }
        }
        deserializer.deserialize_any(ChoiceVisitor)
    }
}

enum SseChoices<'a> {
    Empty,
    First(SseChoiceItem<'a>),
    NotArray,
}

impl<'de> Deserialize<'de> for SseChoices<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ChoicesVisitor;
        impl<'de> Visitor<'de> for ChoicesVisitor {
            type Value = SseChoices<'de>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("choices array")
            }
            sse_other_as!(SseChoices::NotArray; unit, scalar, str, map);
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let Some(first) = seq.next_element::<SseChoiceItem<'de>>()? else {
                    return Ok(SseChoices::Empty);
                };
                drain_seq(seq)?;
                Ok(SseChoices::First(first))
            }
        }
        deserializer.deserialize_any(ChoicesVisitor)
    }
}

struct SseChunk<'a> {
    has_error: bool,
    has_usage: bool,
    choices: Option<SseChoices<'a>>,
}

enum SseTopLevel<'a> {
    Obj(SseChunk<'a>),
    NotObject,
}

impl<'de> Deserialize<'de> for SseTopLevel<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ChunkVisitor;
        impl<'de> Visitor<'de> for ChunkVisitor {
            type Value = SseTopLevel<'de>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("SSE JSON object")
            }
            sse_other_as!(SseTopLevel::NotObject; unit, scalar, str, seq);
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut has_error = false;
                let mut has_usage = false;
                let mut choices = None;
                while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                    match key.as_ref() {
                        "error" => {
                            let _: IgnoredAny = map.next_value()?;
                            has_error = true;
                        }
                        "usage" => {
                            let _: IgnoredAny = map.next_value()?;
                            has_usage = true;
                        }
                        "choices" => choices = Some(map.next_value()?),
                        _ => {
                            let _: IgnoredAny = map.next_value()?;
                        }
                    }
                }
                Ok(SseTopLevel::Obj(SseChunk {
                    has_error,
                    has_usage,
                    choices,
                }))
            }
        }
        deserializer.deserialize_any(ChunkVisitor)
    }
}

/// Detect whether `next` is a Qwen-MT cumulative snapshot revising the tail of `prev`
/// (e.g. `"这里显示"` -> `"这里展示内容"`), as opposed to an unrelated incremental delta
/// (e.g. `"Hello"` -> `" world"`).
fn is_cumulative_prefix_revision(prev: &str, next: &str) -> bool {
    let common = prev
        .chars()
        .zip(next.chars())
        .take_while(|(a, b)| a == b)
        .count();
    let prev_chars = prev.chars().count();
    let next_chars = next.chars().count();
    common >= 2 && common.saturating_mul(2) >= prev_chars && next_chars >= prev_chars
}

struct ThinkingNotifier<'a> {
    callback: Option<&'a dyn Fn()>,
    last_notified: Option<Instant>,
    saw_reasoning: bool,
}

impl<'a> ThinkingNotifier<'a> {
    fn new(callback: Option<&'a dyn Fn()>) -> Self {
        Self {
            callback,
            last_notified: None,
            saw_reasoning: false,
        }
    }

    fn note_thinking(&mut self, has_visible: bool) {
        self.saw_reasoning = true;
        if has_visible {
            return;
        }
        let Some(cb) = self.callback else {
            return;
        };
        let now = Instant::now();
        if self
            .last_notified
            .is_none_or(|t| now.duration_since(t) >= Duration::from_millis(600))
        {
            cb();
            self.last_notified = Some(now);
        }
    }
}

fn process_sse_event(
    payload: &[u8],
    accumulated: &mut String,
    cumulative_active: &mut bool,
    think_filter: &mut ThinkAnswerFilter,
    throttler: &mut PartialThrottler<'_>,
    thinking: &mut ThinkingNotifier<'_>,
) -> Result<SseEventOutcome, TranslationError> {
    if payload == b"[DONE]" {
        return Ok(SseEventOutcome::Done);
    }
    let parsed: SseTopLevel<'_> = serde_json::from_slice(payload).map_err(|_| {
        TranslationError::Other("云端 API 返回了无法读取的流式响应。".into())
    })?;
    let SseTopLevel::Obj(chunk) = parsed else {
        return Err(TranslationError::Other(
            "云端 API 未完成请求，请稍后重试。".into(),
        ));
    };
    if chunk.has_error {
        let info = extract_api_error_info(payload);
        if is_context_length_error(info.code.as_deref(), info.message.as_deref()) {
            return Err(TranslationError::Limit(format_context_limit_error(
                info.message.as_deref(),
            )));
        }
        if is_vision_unsupported_error(
            info.code.as_deref(),
            info.param.as_deref(),
            info.message.as_deref(),
        ) {
            return Err(TranslationError::VisionUnsupported(
                format_vision_unsupported_error(info.message.as_deref()),
            ));
        }
        let msg = match info.message {
            Some(detail) => format!("云端 API 未完成请求：{detail}"),
            None => "云端 API 未完成请求，请稍后重试。".into(),
        };
        return Err(TranslationError::Other(msg));
    }
    let choice = match chunk.choices {
        Some(SseChoices::Empty) => return Ok(SseEventOutcome::Continue),
        Some(SseChoices::First(SseChoiceItem::Obj(c))) => c,
        Some(SseChoices::First(SseChoiceItem::NotObject)) => {
            return Err(TranslationError::Other(
                "云端 API 返回了不兼容的流式响应。".into(),
            ));
        }
        None | Some(SseChoices::NotArray) => {
            if chunk.has_usage {
                return Ok(SseEventOutcome::Continue);
            }
            return Err(TranslationError::Other(
                "云端 API 返回了不兼容的流式响应。".into(),
            ));
        }
    };

    match choice.delta {
        SseDeltaField::Null => {}
        SseDeltaField::Invalid => {
            return Err(TranslationError::Other(
                "云端模型未返回可用的译文。".into(),
            ));
        }
        SseDeltaField::Obj(delta) => {
            if matches!(delta.refusal, SseRefusalField::Refused) {
                return Err(TranslationError::Other(
                    "云端模型未返回可用的译文。".into(),
                ));
            }
            if let SseContentField::Text(ref r) = delta.reasoning_content {
                if !r.is_empty() {
                    thinking.note_thinking(!think_filter.visible().is_empty());
                }
            }
            match delta.content {
                SseContentField::Null => {}
                SseContentField::Invalid => {
                    return Err(TranslationError::Other(
                        "云端 API 返回了不兼容的流式内容。".into(),
                    ));
                }
                SseContentField::Text(token) => {
                    let token = token.as_ref();
                    if token.len() > MAX_RESPONSE_BYTES {
                        return Err(TranslationError::Other(
                            "云端 API 响应过长，请缩短原文后重试。".into(),
                        ));
                    }
                    if !token.is_empty() {
                        if *cumulative_active {
                            if accumulated.is_empty() {
                                accumulated.push_str(token);
                                think_filter.push_delta(token);
                            } else if let Some(suffix) = token.strip_prefix(accumulated.as_str()) {
                                if !suffix.is_empty() {
                                    accumulated.push_str(suffix);
                                    think_filter.push_delta(suffix);
                                }
                            } else if is_cumulative_prefix_revision(accumulated, token) {
                                // Qwen-MT revised an earlier prefix: backtrack the incremental filter.
                                accumulated.clear();
                                accumulated.push_str(token);
                                think_filter.reset();
                                think_filter.push_delta(accumulated);
                            } else {
                                // Gateway served incremental deltas despite Qwen-MT model name:
                                // switch to incremental mode without wiping prior text.
                                *cumulative_active = false;
                                if accumulated.len().saturating_add(token.len())
                                    > MAX_RESPONSE_BYTES
                                {
                                    return Err(TranslationError::Other(
                                        "云端 API 响应过长，请缩短原文后重试。".into(),
                                    ));
                                }
                                accumulated.push_str(token);
                                think_filter.push_delta(token);
                            }
                        } else {
                            if accumulated.len().saturating_add(token.len()) > MAX_RESPONSE_BYTES {
                                return Err(TranslationError::Other(
                                    "云端 API 响应过长，请缩短原文后重试。".into(),
                                ));
                            }
                            accumulated.push_str(token);
                            think_filter.push_delta(token);
                        }
                        let visible = think_filter.visible();
                        if think_filter.is_inside_think() && visible.is_empty() {
                            thinking.note_thinking(false);
                        }
                        throttler.push_visible(visible, false);
                    }
                }
            }
        }
    }

    match choice.finish_reason {
        SseFinishReason::Null => Ok(SseEventOutcome::Continue),
        SseFinishReason::Present(reason) => {
            throttler.push_visible(think_filter.visible(), true);
            if accumulated.is_empty() && thinking.saw_reasoning {
                return Err(TranslationError::Content(REASONING_ONLY_EMPTY_ERROR.into()));
            }
            Ok(SseEventOutcome::Finished(ChatCompletionOutcome {
                content: std::mem::take(accumulated),
                finish_reason: Some(reason.into_owned()),
                has_reasoning: thinking.saw_reasoning,
            }))
        }
        SseFinishReason::OtherNonNull => {
            throttler.push_visible(think_filter.visible(), true);
            if accumulated.is_empty() && thinking.saw_reasoning {
                return Err(TranslationError::Content(REASONING_ONLY_EMPTY_ERROR.into()));
            }
            Ok(SseEventOutcome::Finished(ChatCompletionOutcome {
                content: std::mem::take(accumulated),
                finish_reason: None,
                has_reasoning: thinking.saw_reasoning,
            }))
        }
    }
}

/// Internal zero-DOM SSE stream parser returning [`ChatCompletionOutcome`] directly
/// without wrapping and re-unpacking a synthetic `serde_json::Value`.
fn read_chat_stream_raw<R: BufRead>(
    reader: &mut R,
    cancel: Option<&AtomicBool>,
    on_partial: Option<&mut dyn FnMut(&str)>,
    on_thinking: Option<&dyn Fn()>,
    cumulative: bool,
    max_stream_bytes: usize,
) -> Result<ChatCompletionOutcome, TranslationError> {
    let mut accumulated = String::new();
    let mut cumulative_active = cumulative;
    let mut think_filter = ThinkAnswerFilter::new();
    let mut throttler = PartialThrottler::new(on_partial);
    let mut thinking = ThinkingNotifier::new(on_thinking);
    let mut remaining = max_stream_bytes;
    let mut event_buf: Vec<u8> = Vec::with_capacity(512);
    let mut has_data = false;
    let mut line_buf: Vec<u8> = Vec::with_capacity(512);
    let mut saw_done = false;

    loop {
        check_cancelled(cancel)?;
        line_buf.clear();
        let n = read_line_bounded(reader, &mut line_buf, remaining + 1)?;
        if n == 0 {
            break;
        }
        if n > remaining {
            return Err(TranslationError::Other("云端 API 响应过长，请缩短原文后重试。".into()));
        }
        remaining -= n;

        while matches!(line_buf.last(), Some(b'\n' | b'\r')) {
            line_buf.pop();
        }
        if let Some(rest) = line_buf.strip_prefix(b"data:") {
            let trimmed = rest
                .iter()
                .position(|&b| b != b' ')
                .map_or(&rest[rest.len()..], |i| &rest[i..]);
            if has_data {
                event_buf.push(b'\n');
            }
            event_buf.extend_from_slice(trimmed);
            has_data = true;
        } else if line_buf.is_empty() && has_data {
            has_data = false;
            let outcome = process_sse_event(
                &event_buf,
                &mut accumulated,
                &mut cumulative_active,
                &mut think_filter,
                &mut throttler,
                &mut thinking,
            )?;
            event_buf.clear();
            match outcome {
                SseEventOutcome::Continue => {}
                SseEventOutcome::Done => {
                    saw_done = true;
                    break;
                }
                SseEventOutcome::Finished(val) => return Ok(val),
            }
        }
    }

    // Flush any trailing buffered SSE `data:` lines that arrived right before EOF without a blank line.
    if has_data {
        check_cancelled(cancel)?;
        match process_sse_event(
            &event_buf,
            &mut accumulated,
            &mut cumulative_active,
            &mut think_filter,
            &mut throttler,
            &mut thinking,
        )? {
            SseEventOutcome::Continue => {}
            SseEventOutcome::Done => saw_done = true,
            SseEventOutcome::Finished(val) => return Ok(val),
        }
    }

    check_cancelled(cancel)?;
    if saw_done && !accumulated.is_empty() {
        throttler.push_visible(think_filter.visible(), true);
        return Ok(ChatCompletionOutcome {
            content: accumulated,
            finish_reason: Some("stop".to_string()),
            has_reasoning: thinking.saw_reasoning,
        });
    }
    if saw_done && thinking.saw_reasoning {
        return Err(TranslationError::Content(REASONING_ONLY_EMPTY_ERROR.into()));
    }
    Err(TranslationError::Other("云端 API 未完整返回译文，请重试。".into()))
}

/// Parse an OpenAI Chat Completions SSE stream, supporting standard incremental deltas,
/// reasoning-model `reasoning_content` frames, and Qwen-MT cumulative snapshots.
pub fn read_chat_stream<R: BufRead>(
    reader: &mut R,
    cancel: Option<&AtomicBool>,
    on_partial: Option<&mut dyn FnMut(&str)>,
    cumulative: bool,
    max_stream_bytes: usize,
) -> Result<serde_json::Value, TranslationError> {
    read_chat_stream_with_thinking(reader, cancel, on_partial, None, cumulative, max_stream_bytes)
}

/// Parse an OpenAI Chat Completions SSE stream with an optional thinking-stage callback
/// invoked whenever `reasoning_content` (or `<think>`) tokens arrive before visible output.
pub fn read_chat_stream_with_thinking<R: BufRead>(
    reader: &mut R,
    cancel: Option<&AtomicBool>,
    on_partial: Option<&mut dyn FnMut(&str)>,
    on_thinking: Option<&dyn Fn()>,
    cumulative: bool,
    max_stream_bytes: usize,
) -> Result<serde_json::Value, TranslationError> {
    read_chat_stream_raw(
        reader,
        cancel,
        on_partial,
        on_thinking,
        cumulative,
        max_stream_bytes,
    )
    .map(ChatCompletionOutcome::into_compat_json)
}

pub fn read_line_bounded<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<usize, TranslationError> {
    let mut total = 0usize;
    loop {
        let avail = reader.fill_buf().map_err(|e| {
            if e.kind() == std::io::ErrorKind::Interrupted {
                TranslationError::Cancelled
            } else if e.kind() == std::io::ErrorKind::TimedOut {
                TranslationError::Other("请求超时，请稍后重试。".into())
            } else {
                TranslationError::Other("网络读取中断，请重试。".into())
            }
        })?;
        if avail.is_empty() {
            return Ok(total);
        }
        let (consume, done) = match avail.iter().position(|&b| b == b'\n') {
            Some(pos) => (pos + 1, true),
            None => (avail.len(), false),
        };
        let to_take = consume.min(max_bytes.saturating_sub(total));
        buf.extend_from_slice(&avail[..to_take]);
        reader.consume(to_take);
        total += to_take;
        if done || total >= max_bytes {
            return Ok(total);
        }
    }
}

fn map_http_error(err: HttpError) -> TranslationError {
    match err {
        HttpError::Cancelled => TranslationError::Cancelled,
        HttpError::TlsCert => TranslationError::Other(
            "云端 API 的 HTTPS 证书校验失败，请检查服务地址和系统时间。".into(),
        ),
        HttpError::Timeout => {
            TranslationError::Other("云端 API 请求超时，请检查网络后重试。".into())
        }
        HttpError::TooLarge => {
            TranslationError::Other("云端 API 响应过长，请缩短原文后重试。".into())
        }
        HttpError::Network(_) => {
            TranslationError::Other("无法连接到云端 API，请检查服务地址和网络。".into())
        }
    }
}

#[derive(Debug, Default)]
struct ApiErrorInfo {
    code: Option<String>,
    param: Option<String>,
    message: Option<String>,
    retry_after_secs: Option<u64>,
}

fn sanitize_error_detail(raw: &str) -> Option<String> {
    let mut clean = String::new();
    let mut prev_space = true;
    for ch in raw.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if !prev_space {
                clean.push(' ');
                prev_space = true;
            }
        } else {
            clean.push(ch);
            prev_space = false;
        }
        if clean.chars().count() >= MAX_ERROR_DETAIL_CHARS {
            break;
        }
    }
    let trimmed = clean.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn extract_api_error_info(raw: &[u8]) -> ApiErrorInfo {
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(raw) else {
        return ApiErrorInfo::default();
    };
    let Some(obj) = val.as_object() else {
        return ApiErrorInfo::default();
    };
    let retry_after_secs = obj
        .get("retry_after")
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_f64().filter(|f| *f >= 0.0).map(|f| f.ceil() as u64))
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
        })
        .or_else(|| {
            obj.get("error")
                .and_then(|e| e.get("retry_after"))
                .and_then(|v| {
                    v.as_u64()
                        .or_else(|| v.as_f64().filter(|f| *f >= 0.0).map(|f| f.ceil() as u64))
                })
        });

    if let Some(err_val) = obj.get("error") {
        if let Some(err_obj) = err_val.as_object() {
            let code = err_obj
                .get("code")
                .and_then(|v| v.as_str().map(str::to_string).or_else(|| v.as_i64().map(|n| n.to_string())))
                .or_else(|| err_obj.get("type").and_then(|v| v.as_str().map(str::to_string)));
            let param = err_obj
                .get("param")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let message = err_obj
                .get("message")
                .and_then(|v| v.as_str())
                .and_then(sanitize_error_detail);
            return ApiErrorInfo {
                code,
                param,
                message,
                retry_after_secs,
            };
        }
        if let Some(s) = err_val.as_str() {
            return ApiErrorInfo {
                message: sanitize_error_detail(s),
                retry_after_secs,
                ..Default::default()
            };
        }
    }

    let message = obj
        .get("message")
        .or_else(|| obj.get("detail"))
        .and_then(|v| v.as_str())
        .and_then(sanitize_error_detail);
    ApiErrorInfo {
        message,
        retry_after_secs,
        ..Default::default()
    }
}

/// Returns `true` when an API error indicates prompt/context length exceeded,
/// allowing `translate_incrementally` to split the passage recursively.
pub fn is_context_length_error(code: Option<&str>, message: Option<&str>) -> bool {
    if let Some(c) = code {
        let lc = c.to_ascii_lowercase();
        if matches!(
            lc.as_str(),
            "context_length_exceeded"
                | "max_tokens_exceeded"
                | "string_above_max_length"
                | "tokens_limit_exceeded"
        ) {
            return true;
        }
    }
    let Some(msg) = message else {
        return false;
    };
    let lm = msg.to_ascii_lowercase();
    lm.contains("context_length_exceeded")
        || lm.contains("maximum context length")
        || lm.contains("context length")
        || lm.contains("context window")
        || lm.contains("too many tokens")
        || lm.contains("token limit")
        || lm.contains("tokens limit")
        || lm.contains("prompt is too long")
        || lm.contains("input is too long")
        || lm.contains("range of input length")
        || (lm.contains("input length")
            && (lm.contains("exceed") || lm.contains("limit") || lm.contains("max")))
}

/// Returns `true` when a provider (such as reasoning models `o1`/`o3`/`gpt-5`) rejects
/// the `temperature` parameter in an HTTP 400/422 error payload.
pub fn is_temperature_rejected_error(
    code: Option<&str>,
    param: Option<&str>,
    message: Option<&str>,
) -> bool {
    if param.is_some_and(|p| p.eq_ignore_ascii_case("temperature")) {
        return true;
    }
    let Some(msg) = message else {
        return false;
    };
    let lm = msg.to_ascii_lowercase();
    if !lm.contains("temperature") {
        return false;
    }
    let unsupported_code = code.is_some_and(|c| {
        let lc = c.to_ascii_lowercase();
        lc.contains("unsupported") || lc.contains("invalid")
    });
    unsupported_code
        || lm.contains("unsupported")
        || lm.contains("not support")
        || lm.contains("does not support")
        || lm.contains("only the default")
        || lm.contains("not allowed")
        || lm.contains("unknown parameter")
        || lm.contains("invalid")
        || lm.contains("cannot be")
        || lm.contains("must be 1")
}

/// Returns `true` when an HTTP 400/422 error explicitly rejects an optional thinking-suppression
/// parameter (`enable_thinking`, `thinking`, `reasoning_effort`) so the client can strip and retry.
pub fn is_thinking_param_rejected_error(
    code: Option<&str>,
    param: Option<&str>,
    message: Option<&str>,
) -> bool {
    if param.is_some_and(|p| {
        let lp = p.to_ascii_lowercase();
        lp.contains("enable_thinking") || lp == "thinking" || lp.contains("reasoning_effort")
    }) {
        return true;
    }
    let Some(msg) = message else {
        return false;
    };
    let lm = msg.to_ascii_lowercase();
    let mentions_param = lm.contains("enable_thinking")
        || lm.contains("reasoning_effort")
        || lm.contains("thinking");
    if !mentions_param {
        return false;
    }
    let unsupported_code = code.is_some_and(|c| {
        let lc = c.to_ascii_lowercase();
        lc.contains("unsupported") || lc.contains("invalid") || lc.contains("unknown")
    });
    unsupported_code
        || lm.contains("unsupported")
        || lm.contains("not support")
        || lm.contains("unknown")
        || lm.contains("unrecognized")
        || lm.contains("extra inputs are not permitted")
        || lm.contains("extra_forbidden")
        || lm.contains("invalid")
        || lm.contains("not allowed")
}

/// Returns `true` when an HTTP 400/422 error explicitly rejects Qwen-MT's non-standard
/// `translation_options` or `domains` field (e.g. a strict OpenAI-only proxy).
pub fn is_translation_options_rejected_error(
    code: Option<&str>,
    param: Option<&str>,
    message: Option<&str>,
) -> bool {
    if param.is_some_and(|p| {
        let lp = p.to_ascii_lowercase();
        lp.contains("translation_options") || lp.contains("domains")
    }) {
        return true;
    }
    let Some(msg) = message else {
        return false;
    };
    let lm = msg.to_ascii_lowercase();
    if !lm.contains("translation_options") && !lm.contains("domains") {
        return false;
    }
    let unsupported_code = code.is_some_and(|c| {
        let lc = c.to_ascii_lowercase();
        lc.contains("unsupported") || lc.contains("invalid") || lc.contains("unknown")
    });
    unsupported_code
        || lm.contains("unsupported")
        || lm.contains("not support")
        || lm.contains("unknown")
        || lm.contains("unrecognized")
        || lm.contains("extra inputs are not permitted")
        || lm.contains("invalid")
        || lm.contains("not allowed")
}

fn format_context_limit_error(detail: Option<&str>) -> String {
    match detail {
        Some(d) => format!("云端模型上下文超出上限，请缩短原文后重试（{d}）。"),
        None => "云端模型上下文超出上限，请缩短原文后重试。".into(),
    }
}

/// Returns `true` when an HTTP 400/422 (or inline API error) indicates that the remote
/// model/endpoint does not support multimodal `image_url` / vision inputs, enabling silent
/// fallback to local OCR + text translation.
pub fn is_vision_unsupported_error(
    code: Option<&str>,
    param: Option<&str>,
    message: Option<&str>,
) -> bool {
    if let Some(c) = code {
        let lc = c.to_ascii_lowercase();
        if lc.contains("vision")
            || lc.contains("multimodal")
            || lc.contains("image_not_supported")
            || lc.contains("unsupported_content")
            || lc.contains("unsupported_media")
        {
            return true;
        }
    }
    if let Some(p) = param {
        let lp = p.to_ascii_lowercase();
        if lp.contains("image_url") || lp == "image" || lp == "images" {
            return true;
        }
    }
    let Some(msg) = message else {
        return false;
    };
    let lm = msg.to_ascii_lowercase();

    if lm.contains("image_url") {
        return true;
    }

    let rejected = lm.contains("not support")
        || lm.contains("unsupported")
        || lm.contains("does not")
        || lm.contains("doesn't")
        || lm.contains("cannot")
        || lm.contains("can't")
        || lm.contains("not allowed")
        || lm.contains("disallowed")
        || lm.contains("not enabled")
        || lm.contains("unavailable")
        || lm.contains("only supported")
        || lm.contains("invalid")
        || lm.contains("unknown variant")
        || lm.contains("unexpected")
        || lm.contains("missing")
        || lm.contains("no vision")
        || lm.contains("text-only")
        || lm.contains("text only");

    if (lm.contains("vision")
        || lm.contains("multimodal")
        || lm.contains("multi-modal")
        || lm.contains("image"))
        && rejected
    {
        return true;
    }

    if lm.contains("invalid content type")
        || lm.contains("unsupported content type")
        || lm.contains("content must be a string")
        || lm.contains("content should be a string")
        || lm.contains("chatcompletionrequestcontent")
        || (lm.contains("did not match any variant") && lm.contains("messages"))
        || (lm.contains("expected a string")
            && (lm.contains("content") || lm.contains("messages")))
        || lm.contains("mmproj")
        || lm.contains("text-only model")
        || lm.contains("text only model")
    {
        return true;
    }

    if msg.contains("不支持图片")
        || msg.contains("不支持图像")
        || msg.contains("不支持视觉")
        || msg.contains("不支持多模态")
        || msg.contains("仅支持文本")
        || (msg.contains("不支持")
            && (msg.contains("图片")
                || msg.contains("图像")
                || msg.contains("视觉")
                || msg.contains("多模态")))
    {
        return true;
    }

    false
}

fn format_vision_unsupported_error(detail: Option<&str>) -> String {
    match detail {
        Some(d) => format!("当前模型不支持多模态图片直译（{d}），将自动回退至 OCR 识别翻译。"),
        None => "当前模型不支持多模态图片直译，将自动回退至 OCR 识别翻译。".into(),
    }
}

fn status_error_with_detail(status: u16, detail: Option<&str>) -> String {
    let base = status_error(status);
    match detail {
        Some(d) => format!("{base}（{d}）"),
        None => base,
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Parse an HTTP `Retry-After` header value (either delta-seconds like `"2"` or
/// IMF-fixdate like `"Wed, 21 Oct 2026 07:28:00 GMT"`) into bounded seconds.
pub fn parse_retry_after_secs(header: &str, now_secs: u64) -> Option<u64> {
    let trimmed = header.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(secs) = trimmed.parse::<u64>() {
        return Some(secs.min(MAX_RETRY_AFTER_SECS));
    }
    let target_epoch = parse_http_date_epoch(trimmed)?;
    Some(target_epoch.saturating_sub(now_secs).min(MAX_RETRY_AFTER_SECS))
}

fn parse_http_date_epoch(s: &str) -> Option<u64> {
    // IMF-fixdate: "Wed, 21 Oct 2026 07:28:00 GMT"
    let after_comma = s.split_once(',').map(|(_, r)| r.trim()).unwrap_or(s.trim());
    let parts: Vec<&str> = after_comma.split_whitespace().collect();
    if parts.len() < 5 || !parts[4].eq_ignore_ascii_case("gmt") {
        return None;
    }
    let day: u32 = parts[0].parse().ok()?;
    let month: u32 = match parts[1].to_ascii_lowercase().as_str() {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        "dec" => 12,
        _ => return None,
    };
    let year: i64 = parts[2].parse().ok()?;
    if !(1970..=9999).contains(&year) || !(1..=31).contains(&day) {
        return None;
    }
    let mut hms = parts[3].split(':');
    let hour: u64 = hms.next()?.parse().ok()?;
    let min: u64 = hms.next()?.parse().ok()?;
    let sec: u64 = hms.next()?.parse().ok()?;
    if hms.next().is_some() || hour > 23 || min > 59 || sec > 60 {
        return None;
    }
    // Howard Hinnant's civil-from-days inverse algorithm (Gregorian -> days since 1970-01-01)
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + (day as u64) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + (doe as i64) - 719_468;
    if days < 0 {
        return None;
    }
    Some((days as u64) * 86_400 + hour * 3600 + min * 60 + sec)
}

fn jitter_millis(max_exclusive: u64) -> u64 {
    if max_exclusive == 0 {
        return 0;
    }
    let seq = JITTER_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    (nanos.wrapping_mul(6364136223846793005).wrapping_add(seq * 1442695040888963407))
        % max_exclusive
}

fn compute_retry_delay_with_fallback(
    attempt: u32,
    retry_after_header: Option<&str>,
    body_retry_after_secs: Option<u64>,
    now_secs: u64,
) -> Duration {
    let parsed_secs = retry_after_header
        .and_then(|h| parse_retry_after_secs(h, now_secs))
        .or_else(|| body_retry_after_secs.map(|s| s.min(MAX_RETRY_AFTER_SECS)));
    if let Some(secs) = parsed_secs {
        return if secs == 0 {
            Duration::from_millis(50 + jitter_millis(100))
        } else {
            Duration::from_secs(secs)
        };
    }
    let base_ms = match attempt {
        0 => 300,
        _ => 900,
    };
    Duration::from_millis(base_ms + jitter_millis(200))
}

fn sleep_with_cancel(delay: Duration, cancel: Option<&AtomicBool>) -> Result<(), TranslationError> {
    let deadline = Instant::now() + delay;
    loop {
        check_cancelled(cancel)?;
        let now = Instant::now();
        if now >= deadline {
            return Ok(());
        }
        let step = (deadline - now).min(Duration::from_millis(25));
        std::thread::sleep(step);
    }
}

fn status_error(status: u16) -> String {
    match status {
        401 | 403 => format!("云端 API 验证失败（HTTP {status}），请检查密钥和模型权限。"),
        402 => "云端 API 账户余额或额度不足（HTTP 402）。".into(),
        404 => "云端 API 地址或模型不存在（HTTP 404），请检查配置。".into(),
        429 => "云端 API 达到请求频率或用量限制（HTTP 429），请稍后重试。".into(),
        500..=599 => format!("云端 API 暂时不可用（HTTP {status}），请稍后重试。"),
        _ => format!("云端 API 请求失败（HTTP {status}），请检查配置。"),
    }
}

/// Derive the OpenAI-compatible `GET {base_url}/models` endpoint URL from a
/// configured base URL, stripping a trailing `/chat/completions` suffix if present.
pub fn cloud_models_url(base_url: &str) -> Result<String, String> {
    let normalized = normalize_base_url(base_url)?;
    let lower = normalized.to_ascii_lowercase();
    let root = if lower.ends_with("/chat/completions") {
        &normalized[..normalized.len() - "/chat/completions".len()]
    } else {
        normalized.as_str()
    }
    .trim_end_matches('/');
    if root.to_ascii_lowercase().ends_with("/models") {
        Ok(root.to_string())
    } else {
        Ok(format!("{root}/models"))
    }
}

/// Query `GET {base_url}/models` with an explicit `HttpClient` and optional cancel flag.
pub fn fetch_cloud_models_with_client(
    base_url: &str,
    api_key: &str,
    timeout_secs: u32,
    client: &HttpClient,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<String>, String> {
    let models_url = cloud_models_url(base_url)?;
    let parsed_url = ParsedUrl::parse(&models_url)?;
    let trimmed_key = api_key.trim_matches(' ');
    if trimmed_key.len() > 4096 || !trimmed_key.bytes().all(|b| (0x21..=0x7E).contains(&b)) {
        return Err("API 密钥包含无效字符。请重新复制服务商提供的密钥。".into());
    }
    let mut headers = Vec::new();
    if !trimmed_key.is_empty() {
        headers.push(("Authorization", format!("Bearer {trimmed_key}")));
    }
    let timeout_ms = timeout_secs.saturating_mul(1000).max(5000);
    let (status, raw) = client
        .get_json(&parsed_url, &headers, timeout_ms, cancel)
        .map_err(|e| map_http_error(e).message().to_string())?;
    if status != 200 {
        let info = extract_api_error_info(&raw);
        return Err(status_error_with_detail(status, info.message.as_deref()));
    }
    let val: serde_json::Value = serde_json::from_slice(&raw)
        .map_err(|_| "云端 API 返回了无法读取的模型列表。".to_string())?;
    if val.get("error").is_some() {
        return Err("云端 API 未返回模型列表，请检查密钥和模型权限。".into());
    }
    let entries = val
        .get("data")
        .and_then(|v| v.as_array())
        .or_else(|| val.get("models").and_then(|v| v.as_array()))
        .or_else(|| val.as_array())
        .ok_or_else(|| "云端 API 返回了不兼容的模型列表格式。".to_string())?;

    let mut models = Vec::with_capacity(entries.len());
    for item in entries {
        let id = item
            .get("id")
            .and_then(|v| v.as_str())
            .or_else(|| item.get("name").and_then(|v| v.as_str()))
            .or_else(|| item.as_str());
        if let Some(raw_id) = id {
            let clean = raw_id.trim();
            if !clean.is_empty()
                && clean.chars().count() <= 512
                && !clean.chars().any(|c| (c as u32) < 32 || (c as u32) == 127)
            {
                models.push(clean.to_string());
            }
        }
    }
    models.sort();
    models.dedup();
    Ok(models)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufReader, Cursor, Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicUsize;
    use std::thread;

    #[test]
    fn sse_flushes_eof_accepts_done_without_finish_reason_and_missing_delta() {
        // 1. Provider omits finish_reason and terminates cleanly with data: [DONE] (even without trailing blank line)
        let stream_done_only = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"你好\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"世界\"},\"finish_reason\":null}]}\n\n",
            "data: [DONE]"
        );
        let mut cur = Cursor::new(stream_done_only.as_bytes());
        let val = read_chat_stream(&mut cur, None, None, false, MAX_SSE_WIRE_BYTES).unwrap();
        assert_eq!(val["choices"][0]["message"]["content"], "你好世界");

        // 2. Final chunk carries finish_reason without a `delta` key and no trailing blank line at EOF
        let stream_no_delta = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"Hello\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"finish_reason\":\"stop\"}]}"
        );
        let mut cur2 = Cursor::new(stream_no_delta.as_bytes());
        let val2 = read_chat_stream(&mut cur2, None, None, false, MAX_SSE_WIRE_BYTES).unwrap();
        assert_eq!(val2["choices"][0]["message"]["content"], "Hello");
        assert_eq!(val2["choices"][0]["finish_reason"], "stop");

        // 3. Unexpected EOF without [DONE] or finish_reason still fails as truncated
        let truncated = "data: {\"choices\":[{\"delta\":{\"content\":\"Half\"},\"finish_reason\":null}]}\n\n";
        let mut cur3 = Cursor::new(truncated.as_bytes());
        assert!(read_chat_stream(&mut cur3, None, None, false, MAX_SSE_WIRE_BYTES).is_err());
    }

    #[test]
    fn sse_wire_overhead_does_not_trip_decoded_text_limit() {
        let pad = "p".repeat(320);
        let mut wire = Vec::new();
        for _ in 0..4000 {
            let ev = format!(
                "data: {{\"id\":\"chatcmpl-{pad}\",\"choices\":[{{\"delta\":{{\"content\":\"a\"}},\"finish_reason\":null}}]}}\n\n"
            );
            wire.extend_from_slice(ev.as_bytes());
        }
        wire.extend_from_slice(b"data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n");
        assert!(wire.len() > MAX_RESPONSE_BYTES);
        let mut cur = Cursor::new(wire);
        let val = read_chat_stream(&mut cur, None, None, false, MAX_SSE_WIRE_BYTES).unwrap();
        assert_eq!(val["choices"][0]["message"]["content"].as_str().unwrap().len(), 4000);
    }

    #[test]
    fn qwen_mt_cumulative_detects_flash_and_never_wipes_incremental_deltas() {
        assert!(is_cumulative_stream_model("qwen-mt-flash"));
        assert!(is_cumulative_stream_model("dashscope/qwen-mt-flash-latest"));
        assert!(is_cumulative_stream_model("qwen-mt-lite"));
        assert!(!is_cumulative_stream_model("qwen-mt-turbox"));
        assert!(!is_cumulative_stream_model("qwen-mt-plusx"));

        // Gateway serving incremental deltas under cumulative=true must preserve all tokens!
        let inc = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"Hello\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\" world\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"!\"},\"finish_reason\":null}]}\n\n",
            "data: [DONE]\n\n"
        );
        let mut cur = Cursor::new(inc.as_bytes());
        let val = read_chat_stream(&mut cur, None, None, true, MAX_CUMULATIVE_STREAM_BYTES).unwrap();
        assert_eq!(val["choices"][0]["message"]["content"], "Hello world!");
    }

    #[test]
    fn retry_after_parser_handles_delta_seconds_http_date_and_cap() {
        assert_eq!(parse_retry_after_secs("3", 1000), Some(3));
        assert_eq!(parse_retry_after_secs("9999", 1000), Some(MAX_RETRY_AFTER_SECS));
        // 2026-10-21 07:28:00 GMT == 1792567680
        let target = parse_http_date_epoch("Wed, 21 Oct 2026 07:28:00 GMT").unwrap();
        assert_eq!(
            parse_retry_after_secs("Wed, 21 Oct 2026 07:28:00 GMT", target - 7),
            Some(7)
        );
        assert_eq!(
            parse_retry_after_secs("Wed, 21 Oct 2026 07:28:00 GMT", target + 10),
            Some(0)
        );
        assert_eq!(parse_retry_after_secs("invalid", 1000), None);
    }

    #[test]
    fn cloud_honors_temperature_retries_reasoning_400_maps_limit_and_retries_429() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen_requests = Arc::new(Mutex::new(Vec::<(String, serde_json::Value)>::new()));
        let seen_bg = Arc::clone(&seen_requests);
        let transient_hits = Arc::new(AtomicUsize::new(0));
        let transient_bg = Arc::clone(&transient_hits);

        let srv = thread::spawn(move || {
            for _ in 0..6 {
                let Ok((mut conn, _)) = listener.accept() else {
                    break;
                };
                let mut reader = BufReader::new(conn.try_clone().unwrap());
                let mut first = String::new();
                if reader.read_line(&mut first).unwrap_or(0) == 0 {
                    continue;
                }
                let mut cl = 0usize;
                let mut accept = String::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let t = line.trim();
                    if t.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = t.split_once(':') {
                        if k.eq_ignore_ascii_case("content-length") {
                            cl = v.trim().parse().unwrap_or(0);
                        } else if k.eq_ignore_ascii_case("accept") {
                            accept = v.trim().to_string();
                        }
                    }
                }
                let mut body = vec![0u8; cl];
                if cl > 0 {
                    let _ = reader.read_exact(&mut body);
                }
                let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
                seen_bg.lock().unwrap().push((accept, json.clone()));

                let prompt = json["messages"][0]["content"].as_str().unwrap_or("");
                if prompt.contains("REASONING_TEMP") {
                    if json.get("temperature").is_some() {
                        let err = br#"{"error":{"message":"Unsupported value: 'temperature' does not support 0.7 with this model.","param":"temperature","code":"unsupported_value"}}"#;
                        let hdr = format!(
                            "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            err.len()
                        );
                        let _ = conn.write_all(hdr.as_bytes());
                        let _ = conn.write_all(err);
                    } else {
                        let ok = br#"{"choices":[{"message":{"content":"ok-no-temp"},"finish_reason":"stop"}]}"#;
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            ok.len()
                        );
                        let _ = conn.write_all(hdr.as_bytes());
                        let _ = conn.write_all(ok);
                    }
                } else if prompt.contains("CTX_LIMIT") {
                    let err = br#"{"error":{"message":"This model's maximum context length is 4096 tokens.","code":"context_length_exceeded"}}"#;
                    let hdr = format!(
                        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        err.len()
                    );
                    let _ = conn.write_all(hdr.as_bytes());
                    let _ = conn.write_all(err);
                } else if prompt.contains("TRANSIENT_429") {
                    let hit = transient_bg.fetch_add(1, Ordering::Relaxed);
                    if hit == 0 {
                        let err = br#"{"error":{"message":"Rate limit reached"},"retry_after":0}"#;
                        let hdr = format!(
                            "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nRetry-After: 0\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            err.len()
                        );
                        let _ = conn.write_all(hdr.as_bytes());
                        let _ = conn.write_all(err);
                    } else {
                        let ok = br#"{"choices":[{"message":{"content":"recovered"},"finish_reason":"stop"}]}"#;
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            ok.len()
                        );
                        let _ = conn.write_all(hdr.as_bytes());
                        let _ = conn.write_all(ok);
                    }
                } else if prompt.contains("SSE_ACCEPT") {
                    let sse = b"data: {\"choices\":[{\"delta\":{\"content\":\"streamed\"},\"finish_reason\":null}]}\n\ndata: [DONE]\n\n";
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        sse.len()
                    );
                    let _ = conn.write_all(hdr.as_bytes());
                    let _ = conn.write_all(sse);
                }
                let _ = conn.flush();
            }
        });

        let backend = CloudBackend::new(&format!("http://127.0.0.1:{port}/v1"), "o3-mini", "", 10).unwrap();

        // 1. Reasoning model rejects temperature -> automatic 1-shot retry without temperature succeeds
        let r1 = backend
            .complete_instruction("REASONING_TEMP", 0.7, None, None)
            .unwrap();
        assert_eq!(r1, "ok-no-temp");

        // 2. Context-length HTTP 400 maps directly to TranslationError::Limit (triggers recursive splitting)
        let e2 = backend
            .complete_instruction("CTX_LIMIT", 0.0, None, None)
            .unwrap_err();
        assert!(matches!(e2, TranslationError::Limit(_)), "got: {e2:?}");
        assert!(e2.message().contains("maximum context length"));

        // 3. Transient HTTP 429 retries and succeeds
        let r3 = backend
            .complete_instruction("TRANSIENT_429", 0.0, None, None)
            .unwrap();
        assert_eq!(r3, "recovered");

        // 4. Streaming request sends Accept: text/event-stream and completes on [DONE] without finish_reason
        let mut got_partial = String::new();
        let r4 = backend
            .complete_instruction("SSE_ACCEPT", 0.0, None, Some(&mut |p| got_partial = p.to_string()))
            .unwrap();
        assert_eq!(r4, "streamed");
        assert_eq!(got_partial, "streamed");

        // Verify captured wire payloads & headers
        let reqs = seen_requests.lock().unwrap();
        assert_eq!(reqs.len(), 6);
        assert_eq!(reqs[0].1["temperature"].as_f64(), Some(0.7));
        assert!(reqs[1].1.get("temperature").is_none());
        assert_eq!(reqs[5].0.to_ascii_lowercase(), "text/event-stream");
        let _ = srv.join();
    }

    #[test]
    fn cloud_client_pool_proxy_mode_switches_and_aborts_inflight_requests() {
        let pool = Arc::new(CloudClientPool::new());
        assert_eq!(pool.proxy_mode(), ProxyMode::Auto);
        let c1 = pool.client().unwrap();
        assert_eq!(c1.proxy_mode(), ProxyMode::Auto);

        pool.set_proxy_mode(ProxyMode::Direct);
        assert_eq!(pool.proxy_mode(), ProxyMode::Direct);
        let c2 = pool.client().unwrap();
        assert_eq!(c2.proxy_mode(), ProxyMode::Direct);
        assert!(!Arc::ptr_eq(&c1, &c2));

        // Hanging server -> wait for TCP accept, then pool.abort_active_requests() must unblock immediately (< 1s)
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let release_srv = Arc::new(AtomicBool::new(false));
        let release_bg = Arc::clone(&release_srv);
        let (acc_tx, acc_rx) = std::sync::mpsc::channel::<()>();
        let srv = thread::spawn(move || {
            if let Ok((mut conn, _)) = listener.accept() {
                if release_bg.load(Ordering::Relaxed) {
                    return;
                }
                let _ = acc_tx.send(());
                let _ = conn.set_read_timeout(Some(Duration::from_millis(100)));
                let mut sink = [0u8; 512];
                let _ = conn.read(&mut sink);
                while !release_bg.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(10));
                }
            }
        });

        let pool_bg = Arc::clone(&pool);
        let req_handle = thread::spawn(move || {
            let backend = pool_bg
                .backend(&format!("http://127.0.0.1:{port}/v1"), "gpt-4o-mini", "", 30)
                .unwrap();
            backend.complete_instruction("hang", 0.0, None, None)
        });

        acc_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("mock server did not accept WinHTTP connection in time");
        assert!(
            c2.active_request_count() >= 1,
            "expected in-flight request to be tracked by HttpClient"
        );

        let abort_start = Instant::now();
        pool.abort_active_requests();
        let res = req_handle.join().unwrap();
        let elapsed = abort_start.elapsed();
        release_srv.store(true, Ordering::Relaxed);
        let _ = std::net::TcpStream::connect(("127.0.0.1", port));
        let _ = srv.join();

        assert!(
            matches!(res, Err(TranslationError::Cancelled)),
            "expected Cancelled after abort_active_requests, got: {res:?}"
        );
        assert!(
            elapsed < Duration::from_secs(1),
            "abort_active_requests took too long: {elapsed:?}"
        );
    }

    #[test]
    fn vision_mode_model_detection_and_error_classification() {
        assert_eq!(VisionMode::default(), VisionMode::Auto);
        assert_eq!(VisionMode::from_pref("auto"), VisionMode::Auto);
        assert_eq!(VisionMode::from_pref("always"), VisionMode::Always);
        assert_eq!(VisionMode::from_pref("OFF"), VisionMode::Off);
        assert_eq!(VisionMode::from_pref("unknown"), VisionMode::Auto);
        assert_eq!(VisionMode::Auto.as_pref(), "auto");
        assert_eq!(VisionMode::Always.as_pref(), "always");
        assert_eq!(VisionMode::Off.as_pref(), "off");
        assert!(!VisionMode::Auto.label().is_empty());

        for model in [
            "gpt-4o",
            "gpt-4o-mini",
            "openai/gpt-4.1-mini",
            "gpt-5",
            "o1",
            "o3-mini",
            "o4-mini",
            "qwen-vl-max",
            "qwen2-vl-7b-instruct",
            "Qwen/Qwen2.5-VL-72B-Instruct",
            "qwen3-vl-plus",
            "qvq-max",
            "gemini-2.5-flash",
            "claude-3-5-sonnet-20241022",
            "claude-4-sonnet",
            "claude-sonnet-4-20250514",
            "glm-4v-plus",
            "glm-4.1v-thinking",
            "glm-4.5v",
            "glm-4.6v",
            "kimi-k2.5",
            "pixtral-large-latest",
            "llava:13b",
            "internvl2.5-78b",
            "minicpm-v:8b",
            "llama-3.2-11b-vision-instruct",
            "vl-chat-7b",
            "deepseek-vl2",
        ] {
            assert!(
                is_likely_vision_model(model),
                "expected vision model: {model}"
            );
            assert!(should_use_vision(VisionMode::Auto, model));
            assert!(should_use_vision(VisionMode::Always, model));
            assert!(!should_use_vision(VisionMode::Off, model));
        }

        for model in [
            "",
            "qwen-mt-plus",
            "qwen-mt-turbo",
            "deepseek-chat",
            "deepseek-r1",
            "gpt-3.5-turbo",
            "qwen2.5-7b-instruct",
            "glm-4-flash",
            "glm-4.5",
            "kimi-k2",
            "gemini-embedding-001",
            "my-eval-model",
        ] {
            assert!(
                !is_likely_vision_model(model),
                "expected non-vision model: {model}"
            );
            assert!(!should_use_vision(VisionMode::Auto, model));
            assert!(!should_use_vision(VisionMode::Off, model));
        }
        assert!(should_use_vision(VisionMode::Always, "deepseek-chat"));
        assert!(!should_use_vision(VisionMode::Always, ""));

        assert!(is_vision_unsupported_error(
            Some("invalid_value"),
            Some("messages"),
            Some("Invalid content type. image_url is only supported by certain models.")
        ));
        assert!(is_vision_unsupported_error(
            None,
            None,
            Some("messages[1]: data did not match any variant of untagged enum ChatCompletionRequestContent")
        ));
        assert!(is_vision_unsupported_error(
            None,
            None,
            Some("当前模型不支持多模态图片输入")
        ));
        assert!(!is_vision_unsupported_error(
            Some("unsupported_value"),
            Some("temperature"),
            Some("Unsupported value: 'temperature' does not support 0.2")
        ));
        assert!(!is_vision_unsupported_error(
            Some("context_length_exceeded"),
            None,
            Some("maximum context length exceeded")
        ));
    }

    #[test]
    fn qwen_mt_uses_native_translation_options_and_self_heals_wrong_language_or_rejection() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock qwen-mt server");
        let addr = listener.local_addr().unwrap();
        let captured: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
        let cap_bg = Arc::clone(&captured);

        let srv = std::thread::spawn(move || {
            for _ in 0..6 {
                let (mut conn, _) = match listener.accept() {
                    Ok(c) => c,
                    Err(_) => break,
                };
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;
                loop {
                    let n = conn.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = Some(pos + 4);
                            let hdr = String::from_utf8_lossy(&raw[..pos]);
                            for line in hdr.lines() {
                                if let Some((k, v)) = line.split_once(':') {
                                    if k.trim().eq_ignore_ascii_case("content-length") {
                                        content_len = v.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                        }
                    }
                    if let Some(he) = header_end {
                        if raw.len() >= he + content_len {
                            break;
                        }
                    }
                }
                let body = &raw[header_end.unwrap_or(raw.len())..];
                let json: serde_json::Value =
                    serde_json::from_slice(body).unwrap_or(serde_json::Value::Null);
                cap_bg.lock().unwrap().push(json.clone());

                let content = json["messages"][0]["content"].as_str().unwrap_or("");
                let (status, resp_body) = if content.contains("REJECT_OPTS")
                    && json.get("translation_options").is_some()
                {
                    (
                        "400 Bad Request",
                        r#"{"error":{"message":"Unknown parameter: translation_options","param":"translation_options","code":"invalid_request_error"}}"#,
                    )
                } else if content.contains("WRONG_LANG_FIRST") && !content.contains("翻译为简体中文") {
                    (
                        "200 OK",
                        r#"{"choices":[{"message":{"content":"China destroys mosques and regards Islam as a mental illness."},"finish_reason":"stop"}]}"#,
                    )
                } else {
                    (
                        "200 OK",
                        r#"{"choices":[{"message":{"content":"中国摧毁清真寺，并将伊斯兰教视为“精神疾病”。"},"finish_reason":"stop"}]}"#,
                    )
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = conn.write_all(resp.as_bytes());
            }
        });

        let backend = CloudBackend::new(
            &format!("http://{addr}/v1"),
            "qwen-mt-plus",
            "test-key",
            10,
        )
        .expect("create qwen-mt backend");

        // 1. Standard Spanish -> Chinese uses native `translation_options` + pure source text!
        let tech_tpl = crate::core::prompt::compose_effective_prompt(None, "technical");
        let out = backend
            .translate_plain(
                "China destruye mezquitas y considera el islam como una «enfermedad mental».",
                "auto",
                tech_tpl.as_deref(),
                "",
                None,
                None,
            )
            .expect("qwen-mt translation");
        assert_eq!(out, "中国摧毁清真寺，并将伊斯兰教视为“精神疾病”。");

        // 2. Stripped-options gateway returning English for `zh` auto-retries with explicit prompt!
        let healed = backend
            .translate_plain(
                "WRONG_LANG_FIRST destruye mezquitas y considera el islam.",
                "zh",
                None,
                "",
                None,
                None,
            )
            .expect("healed translation");
        assert_eq!(healed, "中国摧毁清真寺，并将伊斯兰教视为“精神疾病”。");

        // 3. Gateway rejecting `translation_options` (HTTP 400) falls back to standard prompt!
        let fallback = backend
            .translate_plain(
                "REJECT_OPTS sample sentence here.",
                "zh",
                None,
                "",
                None,
                None,
            )
            .expect("fallback prompt translation");
        assert_eq!(fallback, "中国摧毁清真寺，并将伊斯兰教视为“精神疾病”。");

        // 4. Word Card prompt must stay in instruction mode (no `translation_options`)
        let _wc = backend
            .translate_plain(
                "alignments",
                "zh",
                Some(crate::core::prompt::WORD_PROMPT),
                "",
                None,
                None,
            )
            .expect("word card prompt");

        let _ = srv.join();
        let reqs = captured.lock().unwrap();
        assert_eq!(reqs.len(), 6, "expected 1 + 2 + 2 + 1 mock HTTP requests");
        // Request 0: native Qwen-MT with pure source + translation_options + English domains
        assert_eq!(
            reqs[0]["messages"][0]["content"],
            "China destruye mezquitas y considera el islam como una «enfermedad mental»."
        );
        assert_eq!(reqs[0]["translation_options"]["source_lang"], "auto");
        assert_eq!(reqs[0]["translation_options"]["target_lang"], "Chinese");
        assert!(reqs[0]["translation_options"]["domains"]
            .as_str()
            .unwrap_or("")
            .contains("Technical documentation"));
        // Request 2 (retry of WRONG_LANG_FIRST): explicit prompt instruction
        assert!(reqs[2]["messages"][0]["content"]
            .as_str()
            .unwrap_or("")
            .contains("将以下文本翻译为简体中文"));
        // Request 4 (fallback after 400 on REJECT_OPTS): no translation_options
        assert!(reqs[4].get("translation_options").is_none());
        // Request 5 (Word Card): preserves WORD_PROMPT and omits translation_options
        assert!(reqs[5].get("translation_options").is_none());
        assert!(reqs[5]["messages"][0]["content"]
            .as_str()
            .unwrap_or("")
            .contains("alignments"));
    }

    #[test]
    fn reasoning_sse_fires_thinking_callback_without_leaking_reasoning_into_content() {
        let stream_body = concat!(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"Let me analyze...\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"reasoning\":\"Step 2...\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"你好\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"，世界\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let mut cursor = BufReader::new(Cursor::new(stream_body.as_bytes()));
        let thinking_hits = AtomicUsize::new(0);
        let on_thinking = || {
            thinking_hits.fetch_add(1, Ordering::Relaxed);
        };
        let mut partials = Vec::new();
        let mut on_partial = |s: &str| partials.push(s.to_string());

        let val = read_chat_stream_with_thinking(
            &mut cursor,
            None,
            Some(&mut on_partial),
            Some(&on_thinking),
            false,
            MAX_SSE_WIRE_BYTES,
        )
        .expect("reasoning SSE must succeed");

        assert!(
            thinking_hits.load(Ordering::Relaxed) >= 1,
            "expected thinking callback during reasoning_content phase"
        );
        let content = val["choices"][0]["message"]["content"].as_str().unwrap();
        assert_eq!(content, "你好，世界");
        assert!(!content.contains("analyze") && !content.contains("Step 2"));
        assert!(partials.iter().all(|p| !p.contains("analyze") && !p.contains("Step 2")));

        // Reasoning-only stream with zero content yields helpful hint error
        let empty_content_stream = concat!(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"Still thinking...\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n"
        );
        let mut cursor2 = BufReader::new(Cursor::new(empty_content_stream.as_bytes()));
        let err = read_chat_stream_with_thinking(
            &mut cursor2,
            None,
            None,
            None,
            false,
            MAX_SSE_WIRE_BYTES,
        )
        .unwrap_err();
        assert!(err.message().contains("极速翻译"), "unexpected err: {err}");
    }

    #[test]
    fn thinking_suppression_injects_param_and_strips_silently_on_http_400() {
        assert_eq!(
            thinking_suppression_param("https://dashscope.aliyuncs.com/compatible-mode/v1", "qwen3-8b"),
            Some(ThinkingSuppressionParam::EnableThinkingFalse)
        );
        assert_eq!(
            thinking_suppression_param("https://ark.cn-beijing.volces.com/api/v3", "doubao-seed-1-6-250615"),
            Some(ThinkingSuppressionParam::ThinkingDisabled)
        );
        assert_eq!(
            thinking_suppression_param("https://open.bigmodel.cn/api/paas/v4", "glm-4.5-air"),
            Some(ThinkingSuppressionParam::ThinkingDisabled)
        );
        assert_eq!(
            thinking_suppression_param("https://generativelanguage.googleapis.com/v1beta/openai", "gemini-2.5-flash"),
            Some(ThinkingSuppressionParam::ReasoningEffort("none"))
        );
        assert_eq!(
            thinking_suppression_param("https://api.openai.com/v1", "gpt-4o-mini"),
            None
        );

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let captured: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
        let cap_srv = Arc::clone(&captured);

        let srv = std::thread::spawn(move || {
            for idx in 0..2 {
                let (mut conn, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(conn.try_clone().unwrap());
                let mut content_len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.trim().split_once(':') {
                        if k.eq_ignore_ascii_case("content-length") {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                let mut body = vec![0u8; content_len];
                reader.read_exact(&mut body).unwrap();
                let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
                cap_srv.lock().unwrap().push(json);

                let (status, resp_body) = if idx == 0 {
                    (
                        "400 Bad Request",
                        serde_json::json!({
                            "error": {
                                "code": "invalid_request_error",
                                "param": "enable_thinking",
                                "message": "Unrecognized request argument supplied: enable_thinking"
                            }
                        })
                        .to_string(),
                    )
                } else {
                    (
                        "200 OK",
                        serde_json::json!({
                            "choices": [{
                                "message": {
                                    "reasoning_content": "internal thought",
                                    "content": "极速译文"
                                },
                                "finish_reason": "stop"
                            }]
                        })
                        .to_string(),
                    )
                };
                let hdr = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    resp_body.len()
                );
                conn.write_all(hdr.as_bytes()).unwrap();
                conn.write_all(resp_body.as_bytes()).unwrap();
                conn.flush().unwrap();
            }
        });

        let backend = CloudBackend::new(
            &format!("http://127.0.0.1:{port}/v1"),
            "qwen3-8b",
            "",
            15,
        )
        .unwrap()
        .with_suppress_thinking(true);

        let translated = backend
            .complete_instruction("Translate: hi", 0.2, None, None)
            .expect("must strip unsupported enable_thinking and succeed");
        assert_eq!(translated, "极速译文");
        let _ = srv.join();

        let reqs = captured.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].get("enable_thinking"), Some(&serde_json::json!(false)));
        assert!(reqs[1].get("enable_thinking").is_none());
    }

    #[test]
    fn endpoint_caps_caches_400_rejections_and_eliminates_repeat_rtts() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let http_hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = Arc::clone(&http_hits);
        let rejects = Arc::new(AtomicUsize::new(0));
        let rejects_bg = Arc::clone(&rejects);

        let srv = thread::spawn(move || {
            // Expect exactly 4 HTTP requests across 3 translations:
            // Req 1 -> 400 (temperature rejected), Req 2 -> 200 (retry without temp),
            // Req 3 -> 200 (cached NO_TEMPERATURE: no 400!), Req 4 -> 200 (cached NO_TEMPERATURE: no 400!).
            for _ in 0..4 {
                let Ok((mut conn, _)) = listener.accept() else {
                    break;
                };
                let mut reader = BufReader::new(conn.try_clone().unwrap());
                let mut cl = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.trim().split_once(':') {
                        if k.eq_ignore_ascii_case("content-length") {
                            cl = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                let mut body = vec![0u8; cl];
                reader.read_exact(&mut body).unwrap();
                let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
                hits_bg.fetch_add(1, Ordering::SeqCst);

                let (status, resp) = if json.get("temperature").is_some() {
                    rejects_bg.fetch_add(1, Ordering::SeqCst);
                    (
                        "400 Bad Request",
                        r#"{"error":{"message":"Unsupported value: 'temperature' does not support 0.7","param":"temperature","code":"unsupported_value"}}"#,
                    )
                } else {
                    (
                        "200 OK",
                        r#"{"choices":[{"message":{"content":"缓存命中成功"},"finish_reason":"stop"}]}"#,
                    )
                };
                let hdr = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    resp.len()
                );
                conn.write_all(hdr.as_bytes()).unwrap();
                conn.write_all(resp.as_bytes()).unwrap();
                conn.flush().unwrap();
            }
        });

        let base = format!("http://127.0.0.1:{port}/v1");
        let backend = CloudBackend::new(&base, "o3-mini-caps-test", "", 10).unwrap();
        assert!(backend.is_cloud_concurrent());

        for _ in 0..3 {
            let out = backend
                .complete_instruction("Translate: hi", 0.7, None, None)
                .unwrap();
            assert_eq!(out, "缓存命中成功");
        }
        let _ = srv.join();

        assert_eq!(rejects.load(Ordering::SeqCst), 1, "only first request should incur HTTP 400");
        assert_eq!(http_hits.load(Ordering::SeqCst), 4, "3 calls should total 4 HTTP hits (1+1 + 1 + 1)");
        assert!(get_endpoint_caps(&base, "o3-mini-caps-test").contains(EndpointCaps::NO_TEMPERATURE));

        reset_endpoint_caps();
        assert_eq!(get_endpoint_caps(&base, "o3-mini-caps-test"), EndpointCaps::NONE);
    }

    #[test]
    fn incremental_think_filter_handles_qwen_cumulative_prefix_revision_and_unclosed_think() {
        // 1. Qwen-MT cumulative snapshot revising an earlier prefix inside `<think>` -> answer
        let cum = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"<think>草稿一\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"<think>草稿二</think>这里显示\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"<think>草稿二</think>这里展示内容\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n"
        );
        let mut partials = Vec::new();
        let mut on_p = |s: &str| {
            assert!(!s.contains("<think>") && !s.contains("草稿"));
            partials.push(s.to_string());
        };
        let thinking_hits = AtomicUsize::new(0);
        let on_t = || {
            thinking_hits.fetch_add(1, Ordering::Relaxed);
        };
        let mut cur = Cursor::new(cum.as_bytes());
        let outcome = read_chat_stream_raw(
            &mut cur,
            None,
            Some(&mut on_p),
            Some(&on_t),
            true,
            MAX_CUMULATIVE_STREAM_BYTES,
        )
        .unwrap();
        assert!(thinking_hits.load(Ordering::Relaxed) >= 1);
        assert_eq!(partials.last().map(String::as_str), Some("这里展示内容"));
        assert_eq!(clean_translation_text(&outcome.content).unwrap(), "这里展示内容");
    }
}
