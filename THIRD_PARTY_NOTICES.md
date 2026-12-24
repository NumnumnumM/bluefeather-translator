# 第三方组件

蓝羽翻译 2.8.0（原生 Rust 构建）在本地安装版及构建过程中使用以下第三方组件。模型和运行库需独立获取，当前 Git 仓库包含对应的许可文本。

| 组件 | 版本 / 用途 | 来源及许可文本 |
| --- | --- | --- |
| 腾讯混元 Hy-MT2 | 默认 1.8B Q4_K_M；可选 7B | [Hy-MT2](https://github.com/Tencent-Hunyuan/Hy-MT2)、[1.8B GGUF](https://huggingface.co/tencent/Hy-MT2-1.8B-GGUF)、[7B GGUF](https://huggingface.co/tencent/Hy-MT2-7B-GGUF)；Apache-2.0，见 `licenses/LICENSE-Hy-MT2.txt` 和 `licenses/LICENSE-Hy-MT2-7B.txt` |
| llama.cpp | b12306，共享 CPU / Vulkan 推理 | [发布页](https://github.com/ggml-org/llama.cpp/releases/tag/b12306)；MIT，见 `licenses/LICENSE-llama.cpp.txt` |
| Tesseract OCR | 5.5.4，MSYS2 UCRT64 构建 | [发布页](https://github.com/tesseract-ocr/tesseract/releases/tag/5.5.4)；Apache-2.0，许可及依赖说明见 `licenses/ocr/` |
| tessdata_fast | 4.1.0，英语和简体中文识别数据 | [发布页](https://github.com/tesseract-ocr/tessdata_fast/releases/tag/4.1.0)；Apache-2.0，见 `licenses/ocr/tessdata-LICENSE.txt` |
| Rust crates (`windows`, `windows-core`, `serde`, `serde_json`, `pulldown-cmark`, `webview2-com-sys`) | Windows API / WebView2 绑定、GFM Markdown 解析与 JSON 序列化（静态编译） | [crates.io](https://crates.io/)；MIT / Apache-2.0（`pulldown-cmark`、`webview2-com-sys` 为 MIT） |
| KaTeX | 0.16.47（WOFF2-only 离线嵌入于 `assets/preview/`，零 CDN 请求），数学公式排版渲染 | [KaTeX](https://github.com/KaTeX/KaTeX)；MIT，见 `assets/preview/LICENSE-KATEX.txt` |
| LLVM OpenMP / Microsoft VC Runtime | 本地推理及运行库依赖 | 见 `licenses/LICENSE-LLVM-OpenMP` 和 `licenses/LICENSE-Microsoft-VC-Runtime.txt` |

> 注：自 2.0.0 起已全面迁移为原生 Rust + Win32 / Direct2D 架构，不再捆绑 Python、Tcl/Tk 或 PyInstaller 运行时。

OCR 的传递依赖包括 Leptonica、图像编解码库、压缩库和其他运行库，各自适用其许可。完整清单、MSYS2 包及对应源码归档地址见 [OCR-SOURCES.txt](licenses/ocr/OCR-SOURCES.txt)，对应许可文本保存在同目录各组件文件夹中。

安装版保留 `licenses` 和 `ocr/licenses` 目录；重新打包时应一并保留对应组件的声明、许可及源码获取信息。上述第三方许可不代表对蓝羽翻译自身源代码授予同一许可。
