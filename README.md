# 蓝羽翻译 · Bluefeather Translator

Windows 10/11 原生高性能桌面翻译工具（Rust + Win32 + Direct2D / DirectWrite），支持划词翻译、截屏 OCR 翻译、本地 GGUF 模型与兼容 OpenAI Chat Completions 的云端 API。

当前版本 **2.0.0** · 作者 **石帅** · 联系邮箱 **shuaishek@gmail.com**

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/main-dark.png">
    <source media="(prefers-color-scheme: light)" srcset="docs/screenshots/main-light.png">
    <img alt="蓝羽翻译 v2.0 晴空流体主界面" src="docs/screenshots/main-light.png" width="880">
  </picture>
</p>

## 界面效果展示

全套界面基于 Direct2D + DirectWrite 双缓冲矢量渲染实现，自动跟随 Windows 10/11 浅色与深色主题实时切换。

### 主窗口（浅色 / 深色自动同步）

<table>
  <tr>
    <td align="center" width="50%">
      <img src="docs/screenshots/main-light.png" alt="主窗口浅色模式" width="100%" /><br/>
      <sub><b>浅色模式（晴空流体）</b> · 52px 顶栏 + 双悬浮译文卡片</sub>
    </td>
    <td align="center" width="50%">
      <img src="docs/screenshots/main-dark.png" alt="主窗口深色模式" width="100%" /><br/>
      <sub><b>深色模式</b> · 自动跟随系统主题，支持富文本保留与术语命中提示</sub>
    </td>
  </tr>
</table>

### 划词译文浮窗（自定义 Fluent 胶囊滚动条）

<table>
  <tr>
    <td align="center" width="50%">
      <img src="docs/screenshots/popup-dark.png" alt="划词浮窗深色模式" width="380" /><br/>
      <sub><b>深色划词浮窗</b> · 长文平滑滚动 + 固定 / 原文 / 对照 / 收藏 / 朗读</sub>
    </td>
    <td align="center" width="50%">
      <img src="docs/screenshots/popup-light.png" alt="划词浮窗浅色模式" width="380" /><br/>
      <sub><b>浅色划词浮窗</b> · 实时流式上屏与耗时徽标</sub>
    </td>
  </tr>
</table>

### 设置中心

<table>
  <tr>
    <td align="center" width="50%">
      <img src="docs/screenshots/settings-model.png" alt="模型与提示词设置" width="100%" /><br/>
      <sub><b>模型与提示词</b> · 多套翻译配置、本地 Vulkan GPU / CPU 与云端 API 一键切换</sub>
    </td>
    <td align="center" width="50%">
      <img src="docs/screenshots/settings-display.png" alt="显示与排版设置" width="100%" /><br/>
      <sub><b>显示与排版</b> · 字体、字号、行距实时预览与无框蓝羽浮标大小调节</sub>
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
      <sub><b>术语表与代码保护</b> · 最多 300 条术语对齐 + 行内代码 / 命令 / 路径自动保护</sub>
    </td>
  </tr>
</table>

<p align="center">
  <img src="docs/screenshots/dialog-history.png" alt="历史与收藏" width="760" /><br/>
  <sub><b>历史与收藏</b> · SQLite 全文检索、生词卡筛选、双栏实时预览与 JSON / CSV 导出</sub>
</p>

## 2.0.0 架构与界面全面重构

- **原生 Rust + Win32 重写**：完全移除 Python / Tcl/Tk / PyInstaller 运行时，主程序精简为 **单一 ~1 MB 原生可执行文件**（`Bluefeather-Translator.exe`）。
- **极致性能与资源效率**：窗口冷启动约 **21 ms**，后台托盘常驻私有内存约 **2.4 MB**，全事件驱动（`MsgWaitForMultipleObjects` + `SetWinEventHook` + 阻塞式 `GetMessageW` 监听），静默空闲 **0.00% CPU**。
- **晴空流体（Fluent Mica）新界面**：采用 Direct2D + DirectWrite 双缓冲矢量渲染与 Windows 11 浅/深色系统主题自动同步，提供统一 52px 顶栏、双悬浮译文卡片、嵌入式 5 栏目设置页与高对比度划词浮窗。
- **推理运行库去重与引擎提速**：本地 `llama.cpp` CPU 与 Vulkan GPU 共享同一份 `runtime/llama-server.exe`，通过 `GGML_BACKEND_PATH` 动态挂载 `runtime-vulkan/ggml-vulkan.dll`（净省 **46.1 MB**）；同时将 `llama-server` KV 上下文优化至 `4096`，使用原生 WinHTTP 连接池与 `WinHttpQueryDataAvailable` 零缓冲实时 SSE 流式上屏，朗读改用进程内 COM SAPI5（`<5 ms` 启动），截屏 OCR 保留效果出色的 Tesseract 5.5.4 并优化为 8-bit 灰度 BMP 管道传输。
- **100% 兼容既有数据**：用户数据目录升级为 `%LOCALAPPDATA%\Bluefeather-Translator`（首次启动自动无缝迁移旧版用户设置、SQLite 历史/缓存与 DPAPI 加密密钥），并保留 Inno Setup 覆盖升级 AppId。

## 安装

下载 `Bluefeather-Translator-Setup-2.0.0.exe` 在 Windows 10/11 x64 上安装：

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
