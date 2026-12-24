pub mod backend;
pub mod cancel;
pub mod cloud;
pub mod config;
pub mod crypto;
pub mod diff;
pub mod doc_file;
pub mod document;
pub mod glossary;
pub mod history;
pub mod languages;
pub(crate) mod llama_runtime;
pub mod local_engine;
pub mod local_ocr_engine;
pub mod markdown;
pub mod model_manager;
pub mod offline_dict;
pub mod preview_html;
pub mod prompt;
pub mod rich_text;
pub(crate) mod sqlite_ffi;
pub mod srs;
pub mod tm;
pub mod updater;
pub mod word_card;
pub mod zip_lite;

pub const PRODUCT_NAME: &str = "蓝羽翻译";
pub const APP_VERSION: &str = "2.7.1";
pub const CONTACT_EMAIL: &str = "shuaishek@gmail.com";

pub const COMPONENTS: &[(&str, &str, &str, &str)] = &[
    (
        "翻译模型",
        "腾讯混元 Hy-MT2-1.8B-GGUF",
        "Q4_K_M · Apache-2.0",
        "https://huggingface.co/tencent/Hy-MT2-1.8B-GGUF",
    ),
    (
        "可选翻译模型",
        "腾讯混元 Hy-MT2-7B-GGUF",
        "Q4_K_M · Apache-2.0",
        "https://huggingface.co/tencent/Hy-MT2-7B-GGUF",
    ),
    (
        "推理引擎",
        "llama.cpp b12306",
        "CPU / Vulkan 共享运行库 · MIT",
        "https://github.com/ggml-org/llama.cpp/releases/tag/b12306",
    ),
    (
        "OCR 引擎",
        "Tesseract 5.5.4",
        "MSYS2 UCRT64 构建 · Apache-2.0",
        "https://github.com/tesseract-ocr/tesseract/releases/tag/5.5.4",
    ),
    (
        "OCR 语言数据",
        "tessdata_fast 4.1.0",
        "英语和简体中文 · Apache-2.0",
        "https://github.com/tesseract-ocr/tessdata_fast/releases/tag/4.1.0",
    ),
    (
        "数学公式渲染",
        "KaTeX 0.16.47",
        "WOFF2 离线嵌入 · MIT",
        "https://github.com/KaTeX/KaTeX",
    ),
];
