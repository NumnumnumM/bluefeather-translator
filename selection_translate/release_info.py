"""Application identity and attribution for the bundled components."""

PRODUCT_NAME = "蓝羽翻译"
APP_VERSION = "1.5.2"
AUTHOR = "石帅"
CONTACT_EMAIL = "shuaishek@gmail.com"

COMPONENTS = (
    (
        "翻译模型", "腾讯混元 Hy-MT2-1.8B-GGUF", "Q4_K_M · Apache-2.0",
        "https://huggingface.co/tencent/Hy-MT2-1.8B-GGUF",
    ),
    (
        "可选翻译模型", "腾讯混元 Hy-MT2-7B-GGUF", "Q4_K_M · Apache-2.0",
        "https://huggingface.co/tencent/Hy-MT2-7B-GGUF",
    ),
    (
        "推理引擎", "llama.cpp b12306", "CPU / Vulkan · MIT",
        "https://github.com/ggml-org/llama.cpp/releases/tag/b12306",
    ),
    (
        "OCR 引擎", "Tesseract 5.5.4", "MSYS2 UCRT64 构建 · Apache-2.0",
        "https://github.com/tesseract-ocr/tesseract/releases/tag/5.5.4",
    ),
    (
        "OCR 语言数据", "tessdata_fast 4.1.0", "英语和简体中文 · Apache-2.0",
        "https://github.com/tesseract-ocr/tessdata_fast/releases/tag/4.1.0",
    ),
)
