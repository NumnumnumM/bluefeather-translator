# 蓝羽翻译 · Bluefeather Translator

Windows 10/11 原生轻量级全场景桌面翻译与阅读辅助工具（纯 Rust + Win32 + Direct2D / DirectWrite 构建），集无盲区划词浮窗、聚光灯快译、多模态截屏与公式 OCR、本地 GGUF / 云端大模型双引擎、0ms 双轨词卡及多格式文档翻译于一体。

当前版本 **2.8.0** · 运行平台 **Windows 10 / 11 (x64)** · 联系邮箱 **shuaishek@gmail.com**

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/main-dark.png">
    <source media="(prefers-color-scheme: light)" srcset="docs/screenshots/main-light.png">
    <img alt="蓝羽翻译主界面（自动适配浅色与深色主题）" src="docs/screenshots/main-light.png" width="860">
  </picture>
</p>

## 架构与体验特性

- **纯原生极致轻量**：无 Electron / Python 运行时依赖，采用 Direct2D 双缓冲矢量渲染并复用系统内置 `winhttp.dll` 与 `winsqlite3.dll`，主程序单文件约 **1.5 MB**，自动跟随系统浅色 / 深色主题实时切换。
- **瞬时启动与零打扰常驻**：窗口冷启动约 **21 ms**，托盘常驻私有内存约 **2.4 MB**，全阻塞事件驱动架构下后台静默空闲 **0.00% CPU**。
- **60 FPS 真流式保护排版**：译文自动保护代码块、命令、URL、LaTeX 数学公式与自定义术语表，流式生成阶段实时还原样式与已闭合占位符，彻底消除整段阻塞等待。
- **离线友好与数据安全**：API 密钥经本机 Windows DPAPI 加密存储；内置词库、KaTeX 公式预览、翻译记忆（TM）、生词本与本地 GGUF 模型均可完全离线运行。

---

## 核心功能模块

### 1. 全场景划词、聚光灯与多模态截屏 OCR

<table>
  <tr>
    <td align="center" width="50%">
      <img src="docs/screenshots/popup-light.png" alt="划词浮窗浅色模式" width="350" /><br/>
      <sub><b>浅色划词浮窗</b> · 目标语快切、流式上屏与耗时徽标</sub>
    </td>
    <td align="center" width="50%">
      <img src="docs/screenshots/popup-dark.png" alt="划词浮窗深色模式" width="350" /><br/>
      <sub><b>深色划词浮窗</b> · 图钉多开固定、词卡切换与原位公式预览</sub>
    </td>
  </tr>
</table>

- **跨应用无盲区取词**：原生 `WH_MOUSE_LL` 零延迟手势检测配合跨进程 `IUIAutomation2` 富文本选区读取（覆盖浏览器、Electron / CEF、PDF 阅读器，并提供可选的非终端静默剪贴板兜底）；支持**多浮窗图钉固定**（最多 8 张独立置顶卡片）与输入框**原地翻译替换**（`Ctrl + Alt + R`）。
- **聚光灯与桌面悬浮入口**：支持 `Ctrl + Alt + Space` 居中唤起极简**聚光灯快译条**，以及边缘吸附**桌面悬浮快捷栏**（`QuickBar`，全屏游戏/演示自动避让）、鼠标侧键与修饰键双击触发。
- **多模态截屏、贴图与公式预览**：冻结全屏高清选区（支持扫描版 PDF 拖选直达「识图翻译」浮标与 Snipaste 风格置顶缩放**桌面贴图**）；支持 **Vision-LLM 多模态图片直译**、离线 **`PaddleOCR-VL-1.8` 数学公式 LaTeX 识别**、**Windows 原生 WinRT OCR** 与 **Tesseract 5.5.4**，内置全离线沙箱 **KaTeX** 一键原位切换公式与 Markdown 渲染预览。

### 2. 本地 GGUF 与云端大模型双引擎

<table>
  <tr>
    <td align="center" width="50%">
      <img src="docs/screenshots/settings-model.png" alt="云端服务商与提示词配置" width="100%" /><br/>
      <sub><b>云端模型配置</b> · 10 大服务商预设、一键拉取模型与提示词模板</sub>
    </td>
    <td align="center" width="50%">
      <img src="docs/screenshots/dialog-model-manager.png" alt="本地 GGUF 模型管理" width="100%" /><br/>
      <sub><b>本地模型管理</b> · 国内多镜像断点续传、SHA-256 校验与一键切换</sub>
    </td>
  </tr>
</table>

- **云端低延迟流式与思考模型适配**：基于持久 WinHTTP 连接池实现毫秒级取消与流式 SSE 输出；内置 **阿里云百炼 Qwen-MT、DeepSeek、硅基流动、OpenRouter、火山方舟、Google Gemini、OpenAI、智谱 GLM、Ollama、LM Studio** 10 大预设；自动识别思考链（`<think>` / `reasoning_content`）并提供**极速翻译（抑制思考链）**开关。
- **本地离线 GGUF 引擎**：CPU 与 Vulkan GPU 共享 `llama-server.exe`（自动探测独显加速、异常退出自动回收进程、空闲定时卸载释放显存），内置 ModelScope / `hf-mirror` 多源容错下载器，支持应用内一键下载 `Hy-MT2-1.8B`、`Hy-MT2-7B` 与 `PaddleOCR-VL-1.8`。
- **精翻复核、AI 润色与翻译记忆**：支持并行调用第二套模型配置进行**精翻复核**以及多风格 **AI 写作润色**（内置行内 LCS Diff 增删高亮对比）；支持最多 300 条术语表（JSON / CSV 导入导出）、语气预设（标准 / 学术 / 技术 / 口语）与 SQLite **句级翻译记忆（TM）** 0ms 精确复用。

### 3. 0ms 双轨词卡、SM-2 生词本与神经语音朗读

- **0ms 离线 + AI 双轨词卡**：内置 MSZIP 压缩高频英汉词库（零空闲内存，支持词形还原及 `%LOCALAPPDATA%\Bluefeather-Translator\dict\` 下 `.tsv` / ECDICT SQLite 扩展词库），查词 **0ms 秒出音标、词性与考纲标签**，随后无缝融合后台流式 AI 语境释义、双语例句与词根词缀深度解析（切换非简中目标语时自动隔离简中释义）。
- **SM-2 间隔重复生词本**：独立 `vocab_cards` 表持久化存储，提供 4 档记忆评分（重来 / 困难 / 良好 / 简单）与下次复习间隔实时预览，支持主窗口待复习角标提醒、键盘快捷翻卡与无 BOM UTF-8 **Anki `.tsv` 导出**。
- **三引擎神经语音朗读（TTS）**：默认接入 **Microsoft Edge 在线神经语音**（WebSocket 预热长连接 + 14 种中英/多语母语音色 + PCM 内存缓存秒播），支持兼容 OpenAI `/v1/audio/speech` 的**自定义云端 TTS**，断网无感回退 **Windows OneCore / SAPI5** 本地语音；朗读前自动清洗 Markdown 与密集公式符号，主窗口、浮窗与聚光灯全场景支持朗读原文与译文。

### 4. 多格式文档与字幕后台批量翻译

- **全格式排版无损保留**：支持直接拖入或选择 `.txt`、`.md`、`.srt`、`.vtt`、`.ass` / `.ssa`、`.docx`、`.epub`（单文件最高 16 MB），可选输出**纯译文**或**双语对照**。完整保留 Markdown 代码块、字幕时间轴与 ASS 内联 `{\...}` 特效标签、Word 样式排版 / 内嵌文本框 / `<m:oMath>` 原生数学公式以及遗留 GBK 编码附件。
- **独立后台线程与上下文批处理**：文档任务运行于独立 `DocTranslationWorker`，云端模式下与前台划词、聚光灯完全并行，本地推理在分段间隙主动礼让交互请求；字幕采用带上下文滑动窗口批处理与行级独立占位符保护，兼顾对白连贯性与术语一致性。

---

## 默认全局快捷键

所有快捷键均可在「设置 → 快捷键与应用规则」中点击交互式录制（支持单键 `F1–F11`、鼠标侧键 `XButton1/2` 与修饰键双击，单键冲突互不连坐）：

| 功能 | 默认快捷键 | 说明 |
| :--- | :--- | :--- |
| **划词 / 选区翻译** | `Ctrl + Alt + T` | 读取当前选中文本并在光标旁弹出流式译文浮窗 |
| **聚光灯快捷翻译** | `Ctrl + Alt + Space` | 在当前屏幕居中唤起悬浮快译输入条 |
| **截屏 OCR 翻译** | `Ctrl + Alt + O` | 冻结全屏框选区域（支持 `F` 公式识别、`P` 桌面贴图）并直接翻译 |
| **截屏仅识字** | `Ctrl + Alt + S` | 框选截屏执行 OCR / 公式识别并直接复制文本 |
| **原地翻译替换** | `Ctrl + Alt + R` | 将当前活动输入框中的选中文本直接替换为目标语译文 |

---

## 安装与更新

下载最新安装包 `Bluefeather-Translator-Setup-2.8.0.exe` 在 Windows 10/11 x64 上运行安装（已安装 v2.3+ 版本可在「设置 → 关于」一键在线热更新）：

- **按需选择引擎**：安装时可勾选下载本地 `Hy-MT2-1.8B` 模型（约 1.13 GB），也可跳过下载并在「设置 → 模型与提示词」中配置云端 API（或安装后在「本地模型管理」随时下载）。
- **无损覆盖升级**：安装器与内置热更新器（支持 GitHub 直连与加速镜像自动回退、PE 头与 `SHA-256` 严格校验）会自动保留既有配置、已下载 GGUF 模型、SQLite 历史记录与生词本数据。

详细使用指南见 [使用说明](installer/使用说明-在线安装版.txt)。

<details>
<summary><b>近期更新摘要（v2.8.0 / v2.7.1 / v2.7.0）</b></summary>

- **v2.8.0**：全链路第一性原理深度性能与架构重构——消除贴图重绘 33MB 原图克隆、低级鼠标钩子同步 RPC 脱钩隐患与 WebView2 普通截图/空闲内存驻留（180s 自动回收）；新增统一 `CancelToken`、云端 3 并发 + 本地单线程混合调度、文档/字幕/MD 8 路 AIMD 并发批译、`BDC1` 零拷贝二进制词典 + 外部 ECDICT 三态索引路由、紧凑 CSR 翻译记忆与 SQLite v2 索引/LRU/预编译语句缓存；升级 UIA `BuildCache`、事件驱动剪贴板、`ImageInput::Encoded` 零解码直通、帧级流式 TTS 与持久 `WaveOutStream`、Windows CNG 硬件 SHA-256、9-bit Huffman ZIP 与单遍 XML；统一四套 Markdown 解析器至 `pulldown-cmark` 并引入增量流式排版、WebView2 `patch` 增量协议、软件 D2D 脏矩形裁剪与四大列表弹窗虚拟化绘制。
- **v2.7.1**：新增批量文档/字幕行级独立占位符消歧与语气提示词注入；非简中目标语自动隔离内置简中词库释义；完善 DOCX `<m:oMath>` 公式 / `<w:txbxContent>` 文本框、ASS 特效标签与 ZIP 遗留 GBK 附件兼容；精准消除桌面/资源管理器与滚动条等控件上的拖选识图浮标误触发；补充用户扩展词库热重载缓存与本地引擎文档任务互斥确认。
- **v2.7.0**：实现代码 / 公式 / 术语保护与富文本真流式实时还原；扩充跨进程 UIA 选区探测、可选静默剪贴板取词与扫描 PDF 拖选直达「识图翻译」；新增本地模型 ModelScope / `hf-mirror` 多源断点续传与强校验；解耦独立后台文档翻译线程与字幕滑动窗口快译；适配思考模型状态感知与抑制开关并扩充 10 大云端预设；内置 0ms 离线+AI 双轨词卡及 `.docx` / `.epub` / `.ass` / `.vtt` 全格式支持。
</details>

---

## 从源码构建与运行

环境要求：Windows 10/11 x64 + Rust 工具链（`x86_64-pc-windows-msvc` 或 `x86_64-pc-windows-gnu`）。

```powershell
# 运行全量单元与架构不变量测试
cargo test --all-targets

# 构建体积与性能优化的 Release 单文件可执行程序
cargo build --release
```

> 若仓库位于含中文字符的路径下，建议指定纯 ASCII 构建目录：`$env:CARGO_TARGET_DIR = "$env:LOCALAPPDATA\Temp\bluefeather-target"`。`build.rs` 会以纯 Rust 自动嵌入应用图标、版本信息与 Per-Monitor DPI v2 清单，无需外部 `rc.exe` / `windres.exe`。

本地运行时的外部组件目录布局（程序会自动探测当前工作目录或 `%LOCALAPPDATA%\Programs\Bluefeather-Translator`）：

```text
<AppDir>/
  Bluefeather-Translator.exe
  assets/translator.ico
  runtime/llama-server.exe          # 本地推理共享运行库（可选）
  runtime-vulkan/ggml-vulkan.dll    # Vulkan GPU 后端插件，经 GGML_BACKEND_PATH 动态挂载（可选）
  model/Hy-MT2-1.8B-Q4_K_M.gguf     # 本地 GGUF 翻译 / PaddleOCR-VL 模型目录（可选）
  ocr/tesseract.exe                 # Tesseract 5.5.4 OCR 与 tessdata/（可选，默认优先 WinRT OCR）
```

如需打包在线安装程序，将 Release 产物放入 `dist/Bluefeather-Translator/Bluefeather-Translator.exe`，准备好 `runtime-assets/` 组件目录后使用 Inno Setup 6 编译 `installer/Bluefeather-Translator-online.iss` 即可（输出至 `installer/build-online/`）。

---

## 数据隐私与许可

云端翻译模式仅将待处理文本（或启用多模态直译时的选区截图）发送至您所配置的 API 服务商；本地 GGUF 翻译与本地 OCR 全程离线在本机完成。所有用户设置、DPAPI 加密密钥、SQLite 历史缓存与生词本均保存在本机 `%LOCALAPPDATA%\Bluefeather-Translator`。

第三方开源组件声明与许可证全文见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) 及 [licenses](licenses)。
