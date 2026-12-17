# 蓝羽翻译 · Bluefeather Translator

Windows 10/11 原生高性能桌面翻译工具（Rust + Win32 + Direct2D / DirectWrite），支持划词翻译、截屏 OCR 翻译、本地 GGUF 模型与兼容 OpenAI Chat Completions 的云端 API。

当前版本 **2.7.1** · 联系邮箱 **shuaishek@gmail.com**

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/main-dark.png">
    <source media="(prefers-color-scheme: light)" srcset="docs/screenshots/main-light.png">
    <img alt="蓝羽翻译 v2.2 晴空流体主界面" src="docs/screenshots/main-light.png" width="880">
  </picture>
</p>

## 界面效果展示

全套界面基于 Direct2D + DirectWrite 双缓冲矢量渲染实现，自动跟随 Windows 10/11 浅色与深色主题实时切换。

### 主窗口（浅色 / 深色自动同步）

<table>
  <tr>
    <td align="center" width="50%">
      <img src="docs/screenshots/main-light.png" alt="主窗口浅色模式" width="100%" /><br/>
      <sub><b>浅色模式（晴空流体）</b> · 52px 顶栏 + 双悬浮译文卡片，内置润色、清空、互换与回译核对</sub>
    </td>
    <td align="center" width="50%">
      <img src="docs/screenshots/main-dark.png" alt="主窗口深色模式" width="100%" /><br/>
      <sub><b>深色模式</b> · 跟随系统或手动切换明暗主题，支持贴图识字、精翻复核与生词本入口</sub>
    </td>
  </tr>
</table>

### 划词译文浮窗（自定义 Fluent 胶囊滚动条）

<table>
  <tr>
    <td align="center" width="50%">
      <img src="docs/screenshots/popup-dark.png" alt="划词浮窗深色模式" width="380" /><br/>
      <sub><b>深色划词浮窗</b> · 最近目标语言置顶快切 + 自适应 <code>···</code> 溢出菜单与 Fluent 胶囊滚动条</sub>
    </td>
    <td align="center" width="50%">
      <img src="docs/screenshots/popup-light.png" alt="划词浮窗浅色模式" width="380" /><br/>
      <sub><b>浅色划词浮窗</b> · 实时流式上屏、无遮挡悬停提示与耗时徽标</sub>
    </td>
  </tr>
</table>

### 设置中心

<table>
  <tr>
    <td align="center" width="50%">
      <img src="docs/screenshots/settings-model.png" alt="模型与提示词设置" width="100%" /><br/>
      <sub><b>模型与提示词</b> · 服务商快捷预设、一键拉取 <code>/models</code>、API 密钥明暗切换与焦点高亮</sub>
    </td>
    <td align="center" width="50%">
      <img src="docs/screenshots/settings-display.png" alt="显示与排版设置" width="100%" /><br/>
      <sub><b>显示与排版</b> · 字体、字号、行距实时预览、浮标大小与跟随系统 / 浅色 / 深色主题切换</sub>
    </td>
  </tr>
</table>

### 提示词模板、术语表与历史收藏

<table>
  <tr>
    <td align="center" width="50%">
      <img src="docs/screenshots/dialog-prompt.png" alt="翻译提示词模板" width="100%" /><br/>
      <sub><b>翻译提示词模板</b> · 快捷插入 <code>{target_language}</code> / <code>{text}</code> 占位符</sub>
    </td>
    <td align="center" width="50%">
      <img src="docs/screenshots/dialog-glossary.png" alt="术语表与代码保护" width="100%" /><br/>
      <sub><b>术语表与代码保护</b> · 支持 JSON / CSV 导入导出 + 最多 300 条术语对齐 + 代码/命令自动保护</sub>
    </td>
  </tr>
</table>

### 本地模型管理与交互式快捷键录制

<table>
  <tr>
    <td align="center" width="50%">
      <img src="docs/screenshots/dialog-model-manager.png" alt="本地模型管理" width="100%" /><br/>
      <sub><b>本地模型管理</b> · Hy-MT2 1.8B / 7B 一键切换与 HTTP 断点续传 + SHA-256 校验下载</sub>
    </td>
    <td align="center" width="50%">
      <img src="docs/screenshots/dialog-interaction.png" alt="快捷键与应用规则" width="100%" /><br/>
      <sub><b>交互式快捷键录制</b> · 4 组全局快捷键点击即录、实时冲突检测与恢复默认</sub>
    </td>
  </tr>
</table>

<p align="center">
  <img src="docs/screenshots/dialog-history.png" alt="历史与收藏" width="760" /><br/>
  <sub><b>历史与收藏</b> · SQLite 全文检索、生词卡筛选、双栏实时预览与 JSON / CSV 导出</sub>
</p>

### 生词本闪卡复习、多引擎精翻复核与云端模型选择

<table>
  <tr>
    <td align="center" width="50%">
      <img src="docs/screenshots/dialog-vocab.png" alt="生词本闪卡复习" width="100%" /><br/>
      <sub><b>生词本闪卡复习</b> · 掌握度筛选、键盘快捷翻卡、语音朗读与 Anki <code>.tsv</code> 导出</sub>
    </td>
    <td align="center" width="50%">
      <img src="docs/screenshots/dialog-compare.png" alt="多引擎精翻复核对照" width="100%" /><br/>
      <sub><b>多引擎精翻复核</b> · 并行调用第二套本地/云端配置流式重译并一键采用</sub>
    </td>
  </tr>
</table>

<p align="center">
  <img src="docs/screenshots/dialog-model-picker.png" alt="云端模型选择器" width="460" /><br/>
  <sub><b>云端模型选择器</b> · 实时关键词检索、键盘上下导航与 Fluent 胶囊滚动条</sub>
</p>

## 2.7.1 精准体验与边界逻辑加固

- **批量文档/字幕占位符消歧与语气生效**：为字幕与文档批处理中的每一行分配独立占位符前缀（`⟦BFTL1_1⟧`、`⟦BFTL2_1⟧` 等）并合并去重提示，彻底消除同批多行重名冲突；补齐语气预设（学术论文/技术文档/简洁口语）与自定义提示词在 `.srt` / `.vtt` / `.ass` / `.docx` / `.epub` 批处理中的注入。
- **双轨离线词卡目标语纯净隔离**：仅在目标语为简体中文（`zh`）时展示与合并内置简中词库释义与考纲标签；切换至日语、法语、英语、繁体中文等目标语时不再混入简中释义，仅安全补全跨语种权威 IPA 音标与英文原型（`lemma`）。
- **DOCX 公式/文本框、ASS 特效与遗留 GBK 附件兼容**：DOCX 完整保留 Word 原生 `<m:oMath>` / `<m:oMathPara>` 数学公式并同步翻译外层正文与内嵌 `<w:txbxContent>` 文本框段落；ASS 内联 `{\...}` 特效与 `\N` 占位符纳入底层保护（含无术语表与单条回退兜底）；ZIP 容器支持遗留非 UTF-8（GBK）附件名无损打开与重打包，安全校验不变。
- **消除拖选识图浮标误触发**：保持扫描 PDF 拖选识图开箱即用，同时精准屏蔽 Windows 桌面、任务栏、资源管理器文件框选视图以及滚动条/滑块/标签栏/标题栏/工具栏等非文本交互控件上的误弹。
- **扩展词库缓存与本地文档任务互斥保护**：用户 `.tsv` 扩展词库升级为按修改时间与体积自动热重载的有界内存缓存；本地模型卸载、重载或切换时如检测到后台本地文档翻译进行中，先弹出 Fluent 确认安全取消任务，防止强杀引擎；本地子进程超时单测全面移除对 ICMP `ping` 的外部依赖。

## 2.7.0 六大核心体验与架构全面加固

- **代码 / 公式 / 术语保护与富文本真流式**：彻底消除命中 URL、代码、LaTeX 公式、术语表或 `<mtfN>` 样式标签时的整段阻塞退化，流式阶段实时还原已闭合占位符与样式并自动隐藏末尾未闭合半截标记，完成时仍走严格完整还原与兜底校验。
- **攻克划词盲区与拖选区域直达 OCR**：放宽跨进程渲染视图 UIA 选区读取（覆盖 CEF / Electron / Firefox / PDF 子进程等）并增加有界焦点子元素探测；新增可选的非终端静默剪贴板辅助取词开关（严格跳过终端、密码框、全屏与修饰键）；针对扫描版 PDF / 图片文字等无文本拖选区域新增「识图翻译」浮标态，一键内存裁剪直达 OCR 翻译。
- **本地模型国内多镜像断点下载与强校验**：`Hy-MT2-1.8B` / `7B` 升级为 ModelScope + `hf-mirror.com` + `huggingface.co` 多源容错与代理/直连自动切换，支持跨源 `.part` 断点续传校验、`Hy-MT2-1.8B` 固定官方 SHA-256 + `X-Linked-Etag` LFS 摘要动态交叉校验与 24 字节 GGUF v2/v3 深度头校验。
- **独立文档翻译线程与字幕滑动窗口批量快译**：后台文档翻译解耦至独立 `DocTranslationWorker`（云端模式下与划词/聚光灯完全并行；本地推理在分段间隙主动礼让交互请求），字幕改用带上下文滑动窗口编号批处理（漏号/异常自动单条精准兜底）。
- **思考模型流式适配、主流服务商预设扩充与 Edge TTS 韧性加固**：完整识别 `reasoning_content` / `<think>`（思考期实时提示「模型正在思考…」且绝不混入译文），新增「极速翻译（抑制思考链）」开关（兼容 Qwen3 / 豆包 / GLM / Gemini 等混合推理模型，不支持时无感剥离重试）；新增**硅基流动**、**OpenRouter**、**火山方舟 (Doubao)** 与 **Google Gemini (OpenAI 兼容)** 4 大预设；Edge TTS 支持多版本 `Sec-MS-GEC-Version` 轮换与直连容错，回退本地语音时状态栏温和提示。
- **0ms 离线+AI 双轨词卡与全格式文档/字幕支持**：内置 MSZIP 压缩高频核心英汉词典（零空闲内存，支持英文不规则/规则词形还原与 `%LOCALAPPDATA%\Bluefeather-Translator\dict\` 下 `.tsv` / ECDICT SQLite 用户扩展词库），触发词卡 0ms 秒出音标/考纲标签/核心释义并与后台流式 AI 语境义/例句无缝融合（断网亦可离线查词）；新增零外部依赖纯 Rust 有界 ZIP/Inflate（防 Zip Bomb 与路径穿越），文档翻译扩展支持 `.vtt`、`.ass` / `.ssa`（保留 `{\...}` 特效标签与 `\N` 双语）、`.docx` 与 `.epub`（最高 16 MB）。

## 2.6.0 神经语音朗读全面升级、极速起播与全场景朗读原文

- **三引擎神经语音朗读系统（零外部依赖，开箱即用）**：默认接入 **Microsoft Edge 在线神经语音**（原生 WinHTTP WebSocket + 最新 v2 `Sec-MS-GEC` 鉴权与时钟偏差自动校准），内置 7 种实测可用中文神经音色（晓晓、云希、云扬、晓伊、云健、台湾曉臻、粤语曉曼）与 7 种英文/多语神经音色（Ava、Emma、Andrew、Aria、Guy、Hollie、Oliver），支持 13+ 语种自动匹配母语神经音色；新增 **自定义云端 TTS**（兼容 OpenAI `/v1/audio/speech`、硅基流动、Fish Audio、Kokoro 等，密钥经 Windows DPAPI 加密，留空自动复用当前云端翻译配置）；离线或弱网时自动无感回退至增强版 **Windows OneCore（Yaoyao / Kangkang / Natural）+ SAPI5 SSML** 本地引擎。
- **智能朗读预处理与自然断句韵律**：朗读前自动清洗 Markdown 符号、URL、代码块与密集 LaTeX 公式（同时保留 `\underline{\text{...}}` 正文），合并 OCR 软换行与英文断词连字符，按句段与自然标点意群自动赋予真实呼吸停顿（分句 / 句末 / 段落），彻底告别机械念符号与生硬断句。
- **极速起播、双缓冲瞬停与内存缓存**：实现 Edge WebSocket 后台自动预热与长连接复用（消除 `~1s+` 重复代理握手）、首句快启微切分（长段首音无需等整句合成完）、2 槽位流水线预取、进程级 Windows Media Foundation 内存 MP3→PCM 解码（`~3ms`）、双缓冲 `waveOut` 播放（`<10ms` 瞬时停止）与最近 32 段 PCM 内存缓存（重复朗读 `<5ms` 秒播）。
- **全场景「朗读原文」与独立音色设置页**：在主窗口（原文卡片「朗读原文」/ 底栏「朗读译文」）、划词/截屏浮窗（底栏「读原文」、展开原文框内按钮与溢出菜单）、固定浮窗以及聚光灯栏全面支持一键朗读原文与译文并实时高亮切换/停止；在「设置 → 记录与资源」新增独立「语音朗读与音色」卡片，支持引擎切换、中英音色选择、4 档语速调节、云端接口配置与一键中英双语试听。

## 2.5.0 离线公式渲染预览、极速快捷入口与全面架构性能升级

- **离线 KaTeX 数学公式与 Markdown 原位预览**：内置全离线 KaTeX 0.16.47（WOFF2 字体 + MSZIP 压缩静态嵌入、零 CDN 请求、严格 CSP 沙箱），在主窗口（原文 / 译文双栏）、划词浮窗、聚光灯栏与精翻复核对照窗全面支持原位一键切换「预览 / 源码」（源码模式保留原始 LaTeX 与 Markdown 文本，切换零窗口尺寸跳动），配合 WebView2 并行预热、增量块缓存与 `\text{}` 自动转义，实现 60 FPS 丝滑公式排版渲染。
- **全场景极速快捷入口与直达截屏模式**：新增苹果风格边缘吸附桌面悬浮快捷栏（`QuickBar`，自动避让全屏应用）、系统托盘左键/中键快捷触发、单键 `F1–F11` 全局快捷键、鼠标侧键（`XButton1`/`XButton2`）与修饰键双击唤起，并支持直达公式 OCR（`F`）与桌面贴图（`P`/`T`）截屏模式，全部集成至「快捷键与应用规则」统一配置。
- **翻译准确度与稳定性加固**：兼容阿里云百炼 Qwen-MT 原生 `translation_options` 协议，新增缓存与翻译记忆（TM）目标语种错语拦截保护；修复翻译记忆在多字节 UTF-8 字符边界上的潜在切分异常。
- **模块化重构与底层极致优化**：拆分应用控制器、Markdown 引擎、主窗口与划词浮窗为职责清晰的子模块并提取统一内联预览与共享运行库；实现 SQLite 暖启动零写入与编译语句复用、WinHTTP 共享取消守护线程（零每请求线程开销）、懒加载 UIA / SAPI5 / WebView2、60 FPS 单次合批流式重绘与空闲点击零唤醒，全面降低内存占用、CPU 开销与主程序体积。

## 2.4.0 七大生产力与多模态功能重磅升级

- **离线公式 / 文档 OCR（PaddleOCR-VL-1.8 GGUF + LaTeX 保护）**：复用已内置的 `llama.cpp`（`mtmd.dll` + Vulkan GPU 加速，零 Python、零额外 DLL），在「本地模型管理」新增 ModelScope 国内直连断点下载 `PaddleOCR-VL-1.8`（0.9B 多模态 GGUF + 视觉编码器，SHA-256 严格校验），可在「设置 → 记录与资源 → 截屏 OCR 引擎」切换为「公式 OCR (VL)」离线高精度识别数学公式与图文混排，并自动启用 LaTeX 公式占位符保护（`$...$` / `$$...$$` / `\(...\)` / `\[...\]`），翻译不破坏公式。
- **Vision-LLM 多模态截屏直译**：自动识别视觉大模型（GPT-4o / Qwen-VL / Gemini / GLM-4V / Claude 等），截屏或主窗口贴图/拖图可直接走多模态 `image_url` 流式直译；模型不支持或使用本地引擎时无感回退 OCR，并支持在设置中切换「自动 / 始终启用 / 仅 OCR」。
- **聚光灯快捷翻译栏（Spotlight Quick Bar）**：新增独立第 5 组全局快捷键 `Ctrl + Alt + Space`（及托盘入口），在光标所在屏居中唤起极简悬浮快译条，支持 `Enter` 即时流式展开、目标语快切、一键复制 / 钉住到桌面 / 转入主窗口 / 词卡 / 朗读与 `Esc` 取消关闭。
- **精翻复核 & AI 润色行内 Diff 差异高亮**：内置中英文混合分词 LCS Diff 引擎与 RichEdit 4.1 增删底纹/删除线渲染；精翻复核对照窗与主窗口 AI 润色均支持一键开关「差异高亮 / 差异对比」，同时复制与采用始终输出纯净译文。
- **SM-2 间隔重复生词本 + 独立表存储**：新增标准 SM-2 记忆算法与独立 `vocab_cards` SQLite 表（幂等迁移历史收藏词卡）；复习弹窗升级为 4 档记忆评分（`1 重来 / 2 困难 / 3 良好 / 4 简单`，带实时下次复习间隔预览），主窗口顶栏「生词本」实时显示待复习角标（`生词本 · N`）。
- **多浮窗图钉固定（Pin & Fork）+ 截屏贴图（Snipaste 风格）**：划词浮窗点击「固定」后分叉为独立置顶卡片（最多 8 张），下次划词自动新建新浮窗并错位避让；截屏工具栏新增「贴图」（`P` / `T`），支持多张置顶桌面贴图（左键拖拽、滚轮 25%–400% 缩放、`Ctrl + 滚轮` 调透明度、右键复制 / OCR 翻译 / OCR 仅识字 / 公式识别 LaTeX / 关闭全部）。
- **常规译文 Markdown / 等宽代码渲染 + 句级翻译记忆（TM）**：主窗口、划词浮窗与聚光灯栏统一支持流式防闪烁 Markdown 标题、列表、粗斜体与 `Consolas` 等宽代码块渲染；新增句级翻译记忆（`translation_memory` SQLite 表），精确命中 0 ms 秒出（`TM 命中`），模糊命中自动注入安全转义参考提示，支持设置页开关与清空管理。

## 2.3.3 在线更新多通道容错与代理回退

- **更新检查四层容错链**：检查更新优先按当前系统代理（`ProxyMode::Auto`）访问 GitHub REST API；遇到共享代理 IP 触发 `HTTP 403/429` 限流或代理异常时，自动回退直连 API，继而无速率限制的 GitHub 网页通道（`releases/latest` 重定向 + `expanded_assets` 内联 SHA-256 摘要），并在已配置更新镜像时支持镜像 `302` 跳转 + `SHA256SUMS.txt` 兜底检查，彻底解决开代理限流或直连超时导致的检查失败。
- **更新下载代理/直连自动回退**：下载更新程序与 `SHA256SUMS.txt` 校验文件时，如 `ProxyMode::Auto` 遭遇传输超时或代理中断，自动在同一目标 URL 上回退直连重试一次，并严格保持直连 GitHub 校验优先、PE 文件头检测与 fail-closed SHA-256 完整性校验。

## 2.3.2 稳定性与核心链路全面加固

- **系统代理自动适配与 ≤10 ms 即时取消**：外部云端 API、在线更新与模型下载默认启用 Windows 系统自动代理（`WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY`，自动兼容 Clash / v2rayN / 企业代理，本地回环 `127.0.0.1`/`localhost` 保持直连），并在全链路（发送、读取及全部 4 条流式读取）支持毫秒级取消中断，彻底消除取消或退出卡顿。
- **本地引擎与崩溃自诊加固**：修复中文用户名/GBK 路径下 Vulkan GPU 检测误回退纯 CPU 的问题；将 `llama-server.exe` 绑定至 Win32 Job Object（`KILL_ON_JOB_CLOSE`）防止异常退出后孤儿进程泄漏显存；新增 API Key 自动脱敏的崩溃落盘日志（`%LOCALAPPDATA%\Bluefeather-Translator\logs\crash.log`）；完善云端 SSE 兼容（长译文解耦 16 MiB 帧预算、无 `finish_reason` 的 `[DONE]`、透传 `temperature` 与 429/5xx 遵循 `Retry-After` 自动重试）。
- **数据安全、模型下载与更新器防呆**：历史裁剪不再误删生词本词卡，也不再在收藏满 1,000 条后丢弃新译文；词卡「深度解析」完整保留 JSON/Markdown 原有释义与例句；模型下载替换前校验完整性与 `GGUF` 魔数并提供 `.bak` 回滚；在线更新优先直连 GitHub 校验 `SHA256SUMS.txt` 并严格 fail-closed；支持 `http://localhost`（Ollama/LM Studio），双语 Markdown 导出完整保留代码块与排版标记，修复中英混排技术句自动语言误判。
- **Windows 系统集成与 UI 交互全面精修**：全局快捷键逐槽独立注册（单键冲突不再连坐其余 3 键）、录制时自动暂停全局拦截；截屏升级为单次全屏 BGRA 共享（覆盖层支持双击确认与右键重选、透明 PNG 白底合成、真实显示器 DPI 传参）；剪贴板排除 `Win+V` 污染、保护终端免受 `Ctrl+C` 误杀并放宽 UWP/WebView2 UIA；修复划词浮窗点下拉菜单误关、补齐 `Esc` 关闭、取消/报错保留底栏操作与缩放手柄，切主题/字号完整保留富文本样式，补齐全窗体 `WM_CAPTURECHANGED`、弹窗 `Tab` 焦点切换与 Win11 贴靠布局支持。

## 2.3.1 界面质感与丝滑流式体验升级

- **苹果级极简质感打磨与全页面空间重构**：采用高雅中性灰边框、轻盈无边框悬停胶囊、统一 52px 顶栏、高光微细节与 60 FPS 丝滑悬停微动效；精细优化主窗口、设置 5 大栏目、划词浮窗及全部 10 个弹窗的边距、留白比例、滚轮裁剪与图文光学居中对齐。
- **60 FPS 液态墨水渐显与临界阻尼弹簧伸展**：新增自适应 60 FPS 流式字符缓动器与逐字符立方缓出墨水渐显动画；彻底修复划词浮窗换行自动拉长时的窗口闪烁、黑边与滚动跳动，采用 `WS_CLIPCHILDREN` + 瞬态分层 + Direct2D 离屏缓冲桶化复用 + 原子同步重绘与临界阻尼弹簧平滑拉长。
- **稳定性与排版关键修复**：修复划词译文与词卡未按设置生效译文行距的问题；修复精翻复核对照与生词本弹窗左上角残留未隐藏原文框的问题；修复术语/代码保护扫描器在中文与 ASCII 混排文本（如 `4K分辨率`）下的 UTF-8 字符边界崩溃问题，点击「精翻复核」稳定流畅。

## 2.3.0 新功能与体验升级

- **应用内在线更新（极速热更新 + 静默安装 + 国内加速镜像）**：启动后后台静默检测 GitHub Releases（每日最多一次，不拖慢启动），发现新版本时在顶栏展示「新版 vX.Y.Z」胶囊；内置全新 Fluent 更新与状态弹窗，支持 **~1.5 MB 主程序 2 秒极速热更新**（自动校验 `SHA-256` 与 PE 文件头、失败自动回滚）和 **Inno Setup 静默覆盖升级**，并支持在「设置 → 关于」切换直连 GitHub / `gh-proxy` / `ghfast` / 自定义 HTTPS 加速镜像（镜像失败自动回退直连）。
- **结构化交互式词卡全面升级**：彻底消除词卡原始 Markdown 格式符号外露，升级为带音标、彩色词性标签、分级例句、同近义词/词形可点击下钻与返回栈的词典卡片；新增「深度解析（词根词缀与近义辨析）」、朗读单词与例句、SQLite 0ms 本地词卡缓存、纯净 Anki `.tsv` 导出，以及「划选单个词直接展示词卡」开关。
- **划词浮窗自适应高度与智能加宽**：基于原生 `MSFTEDIT` `EM_REQUESTRESIZE` 实时测量译文排版真实高度，突破原固定高度上限并在显示器工作区内平滑展开与自适应加宽，长译文与展开词卡一目了然。

## 2.2.0 新功能与全场景升级

- **云端连接池 + 常用服务商预设 + 一键拉取模型**：复用持久 WinHTTP 连接池降低云端首字延迟；新增「常用服务商 ▾」（阿里云百炼 Qwen-MT、DeepSeek、OpenAI、智谱 GLM、Ollama、LM Studio）与「拉取模型」自动查询 `/models` 列表，并扩展支持 `qwen-mt-turbo` 累积 SSE。
- **冻结全彩截屏选区与内联操作栏**：框选截屏前先瞬时冻结全屏画面，选区外暗化、选区内 100% 原始清晰度，带像素尺寸气泡与浮动操作栏（「翻译」「仅识字」「取消」）。
- **智能语音朗读升级**：自动识别中/日/韩/英切换对应 SAPI5 语音包，支持在「设置 → 记录与资源」调整 4 档朗读语速（`0.8×` / `1.0×` / `1.25×` / `1.5×`），播完自动重置朗读状态。
- **主窗口快捷操作 + 手动主题切换**：原文卡新增「清空」「润色 ▾」，译文卡新增「互换」「回译校验」；「设置 → 显示与排版」新增「跟随系统 / 浅色 / 深色」3 档界面主题即时切换。
- **应用内检查更新**：「设置 → 关于」新增「检查更新」，直连 GitHub Releases 检查新版本并一键跳转下载安装程序。
- **剪贴板贴图 & 拖拽图片 OCR 翻译**：在主窗口按 `Ctrl + V` 粘贴截图，或直接拖入 / 选取 `.png` / `.jpg` / `.bmp` / `.webp` 图片，自动本地 OCR 识字并翻译。
- **多引擎精翻复核对照**：主窗口与划词浮窗均提供「复核」入口，支持选择第二套本地或云端配置并行流式重译、双栏实时对照与一键「采用复核译文」。
- **AI 写作润色与改写**：主窗口与划词浮窗均内置「润色」模式（「润色表达」「语法纠错」「正式商务」「精简提炼」），在原文语言内原位优化表达并与翻译缓存隔离。
- **生词本闪卡复习 + Anki 导出**：主窗口顶栏与设置页一键进入「生词本闪卡复习」，支持掌握状态筛选、键盘快捷键（空格 / `←` `→` / `M`）、实时朗读与无 BOM UTF-8 Anki `.tsv` 卡片导出。

## 2.1.0 新功能与全面体验升级

- **全量 Fluent Direct2D 交互与模块化架构**：所有 `MessageBoxW` 全面替换为深/浅色同步的 Fluent Direct2D 弹窗；所有弹窗内置自定义胶囊滚动条鼠标拖拽与多显示器实时 `WM_DPICHANGED` 缩放；`src/ui/dialogs/` 完成 9 个子模块拆分。
- **划词浮窗升级**：卡片顶栏内置「目标语言快切」胶囊，切换即重译；单英文词自动提供「词卡」入口；截屏译文新增一键「复制原文」。
- **交互式快捷键录制 + 4 组全局快捷键**：点击组合键胶囊直接录制并实时检测重复冲突，支持「恢复默认」；新增 **原地翻译替换**（`Ctrl + Alt + R`，直接替换当前输入框选区并无损恢复剪贴板）与 **截屏识字（仅复制）**（`Ctrl + Alt + S` / 托盘菜单）。
- **双引擎截屏 OCR**：新增 Windows 10/11 原生 WinRT `Windows.Media.Ocr` 引擎（默认自动优先，毫秒级免外部进程），不可用时无缝回退 Tesseract 5.5.4，可在「设置 → 记录与资源」自由切换。
- **场景与语气预设**：主窗口顶栏一键切换「标准直译 / 学术论文 / 技术文档 / 简洁口语」，自动组合提示词并与翻译缓存隔离。
- **术语表导入 / 导出**：支持 JSON 与防公式注入 RFC-4180 CSV 一键导入导出，方便跨设备同步与团队共享。
- **应用内本地模型管理**：自动扫描本机 GGUF 模型与占用空间，一键切换/删除，并支持 HTTP `Range` 断点续传 + 流式 SHA-256 校验下载 `Hy-MT2-1.8B` 与 `Hy-MT2-7B`。
- **拖拽文档与字幕翻译**：直接将 `.txt` / `.md` / `.srt` 拖入主窗口（或点击底部「文档翻译」），支持纯译文与双语对照输出，完整保留 Markdown 代码块与 SRT 时间轴。

## 2.0.0 架构与界面全面重构

- **原生 Rust + Win32 重写**：完全移除 Python / Tcl/Tk / PyInstaller 运行时，主程序精简为 **单一 ~1 MB 原生可执行文件**（`Bluefeather-Translator.exe`）。
- **极致性能与资源效率**：窗口冷启动约 **21 ms**，后台托盘常驻私有内存约 **2.4 MB**，全事件驱动（`MsgWaitForMultipleObjects` + `SetWinEventHook` + 阻塞式 `GetMessageW` 监听），静默空闲 **0.00% CPU**。
- **晴空流体（Fluent Mica）新界面**：采用 Direct2D + DirectWrite 双缓冲矢量渲染与 Windows 11 浅/深色系统主题自动同步，提供统一 52px 顶栏、双悬浮译文卡片、嵌入式 5 栏目设置页与高对比度划词浮窗。
- **推理运行库去重与引擎提速**：本地 `llama.cpp` CPU 与 Vulkan GPU 共享同一份 `runtime/llama-server.exe`，通过 `GGML_BACKEND_PATH` 动态挂载 `runtime-vulkan/ggml-vulkan.dll`（净省 **46.1 MB**）；同时将 `llama-server` KV 上下文优化至 `4096`，使用原生 WinHTTP 连接池与 `WinHttpQueryDataAvailable` 零缓冲实时 SSE 流式上屏，朗读改用进程内 COM SAPI5（`<5 ms` 启动），截屏 OCR 保留效果出色的 Tesseract 5.5.4 并优化为 8-bit 灰度 BMP 管道传输。
- **100% 兼容既有数据**：用户数据目录升级为 `%LOCALAPPDATA%\Bluefeather-Translator`（首次启动自动无缝迁移旧版用户设置、SQLite 历史/缓存与 DPAPI 加密密钥），并保留 Inno Setup 覆盖升级 AppId。

## 安装

下载 `Bluefeather-Translator-Setup-2.7.0.exe` 在 Windows 10/11 x64 上安装（或已有 v2.3+ 版本直接在软件内一键在线热更新）：

- 安装时可选下载 Hy-MT2 1.8B Q4_K_M 模型（约 1.13 GB），或选择已有兼容 GGUF 文件。
- 使用云端 API 时可跳过模型下载，在「设置 → 模型与提示词」填写 Base URL、模型 ID 和 API Key（Windows DPAPI 加密保存）。
- 支持从旧版直接覆盖更新：安装器会自动退出后台旧版、清理旧版 Python `_internal/` 与重复的 Vulkan DLL，完整保留已下载模型、用户设置与开机启动状态。

详细操作见 [使用说明](installer/使用说明-在线安装版.txt)。

## 核心功能

- **划词翻译**：原生 `WH_MOUSE_LL` 零 GIL 手势检测 + COM `IUIAutomation2` 延迟富文本读取，点击蓝羽浮标即在选区旁展开流式译文，支持固定、原文对照、自由拖拽缩放与 CF_HTML 富文本复制。
- **截屏 OCR 翻译**：支持主窗口、通知区域菜单或 `Ctrl + Alt + O` 跨多显示器框选截屏，内置 Tesseract 5.5.4（`eng+chi_sim`）本地识别，支持原文校正与 PDF 合并折行。
- **本地 / 云端双引擎**：本地支持 `llama.cpp` Vulkan GPU 自动加速与 CPU 回退、按需加载与空闲自动释放；云端支持标准增量 SSE 与 Qwen-MT-Plus 累积快照流、400/422/501 自动非流式回退。
- **生产力阅读工具**：多套模型配置、自定义提示词模板（`{text}` / `{target_language}`）、术语表与代码/命令自动保护、长文分段与段落对照、SQLite 历史/缓存/收藏（支持 JSON 与防公式注入 CSV 导出）、生词卡与 SAPI5 原生朗读。

## 从源码构建与运行

环境要求：Windows 10/11 x64 + Rust 工具链（`x86_64-pc-windows-gnu` 或 `x86_64-pc-windows-msvc`）。

```powershell
# 运行全量回归测试（涵盖云端累积/增量 SSE、实时首 token 到达、富文本、SQLite 历史/缓存/迁移、DPAPI 配置加密等）
cargo test

# 构建极致体积优化的 Release 单文件可执行程序
cargo build --release
```

> 若仓库位于含中文字符的路径下且使用 GNU 工具链，建议指定纯 ASCII 临时构建目录，例如 `$env:CARGO_TARGET_DIR = "$env:LOCALAPPDATA\Temp\bluefeather-target"`。

构建产物 `Bluefeather-Translator.exe` 位于 `<target>/release/Bluefeather-Translator.exe`（构建脚本 `build.rs` 会以纯 Rust 自动嵌入 `assets/translator.ico`、版本信息与 Per-Monitor DPI v2 清单，无需额外 `rc.exe` / `windres.exe`）。

本地运行时的外部组件目录结构（开发时应用会自动探测当前目录或 `%LOCALAPPDATA%\Programs\Bluefeather-Translator`）：

```text
<AppDir>/
  Bluefeather-Translator.exe
  assets/translator.ico
  runtime/llama-server.exe          # 共享 CPU/基础运行库
  runtime-vulkan/ggml-vulkan.dll    # 仅保留 Vulkan 后端插件（通过 GGML_BACKEND_PATH 加载）
  model/Hy-MT2-1.8B-Q4_K_M.gguf     # 默认本地模型（可选）
  ocr/tesseract.exe                 # Tesseract 5.5.4 OCR 与 tessdata/
```

## 构建安装包

1. 将编译好的 `Bluefeather-Translator.exe` 复制到 `dist/Bluefeather-Translator/Bluefeather-Translator.exe`。
2. 准备外部组件目录 `runtime-assets/`（包含 `licenses/`、`runtime/`、`runtime-vulkan/ggml-vulkan.dll` 与 `ocr/`）。
3. 使用 Inno Setup 6 编译 `installer/Bluefeather-Translator-online.iss`，输出安装包位于 `installer/build-online/`。

## 数据与许可

云端模式会将待翻译文本发送给所配置的服务商；截屏翻译在本地完成 OCR 后仅发送识别文本。所有本地设置、历史记录与缓存保存在 `%LOCALAPPDATA%\Bluefeather-Translator`。第三方组件声明与许可见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) 及 [licenses](licenses)。
