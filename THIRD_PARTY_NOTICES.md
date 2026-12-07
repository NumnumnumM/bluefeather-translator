# 第三方组件

蓝羽翻译的本地安装版使用以下第三方组件。模型和运行库需独立获取，当前 Git 仓库包含对应的许可文本。

| 组件 | 版本 / 用途 | 来源及许可文本 |
| --- | --- | --- |
| 腾讯混元 Hy-MT2 | 默认 1.8B Q4_K_M；可选 7B | [Hy-MT2](https://github.com/Tencent-Hunyuan/Hy-MT2)、[1.8B GGUF](https://huggingface.co/tencent/Hy-MT2-1.8B-GGUF)、[7B GGUF](https://huggingface.co/tencent/Hy-MT2-7B-GGUF)；Apache-2.0，见 `licenses/LICENSE-Hy-MT2.txt` 和 `licenses/LICENSE-Hy-MT2-7B.txt` |
| llama.cpp | b12306，CPU / Vulkan 推理 | [发布页](https://github.com/ggml-org/llama.cpp/releases/tag/b12306)；MIT，见 `licenses/LICENSE-llama.cpp.txt` |
| Tesseract OCR | 5.5.4，MSYS2 UCRT64 构建 | [发布页](https://github.com/tesseract-ocr/tesseract/releases/tag/5.5.4)；Apache-2.0，许可及依赖说明见 `licenses/ocr/` |
| tessdata_fast | 4.1.0，英语和简体中文识别数据 | [发布页](https://github.com/tesseract-ocr/tessdata_fast/releases/tag/4.1.0)；Apache-2.0，见 `licenses/ocr/tessdata-LICENSE.txt` |
| Python | Windows 应用运行时 | 许可见 `licenses/LICENSE_PYTHON.txt` |
| Tcl/Tk | 界面运行时 | 许可见 `licenses/LICENSE-Tcl-Tk.txt` |
| PyInstaller | Windows 应用打包 | 许可及引导程序例外见 `licenses/LICENSE-PyInstaller.txt` |
| LLVM OpenMP / Microsoft VC Runtime | 本地推理及运行库依赖 | 见 `licenses/LICENSE-LLVM-OpenMP` 和 `licenses/LICENSE-Microsoft-VC-Runtime.txt` |

OCR 的传递依赖包括 Leptonica、图像编解码库、压缩库和其他运行库，各自适用其许可。完整清单、MSYS2 包及对应源码归档地址见 [OCR-SOURCES.txt](licenses/ocr/OCR-SOURCES.txt)，对应许可文本保存在同目录各组件文件夹中。

安装版保留 `licenses` 和 `ocr/licenses` 目录；重新打包时应一并保留对应组件的声明、许可及源码获取信息。上述第三方许可不代表对蓝羽翻译自身源代码授予同一许可。
