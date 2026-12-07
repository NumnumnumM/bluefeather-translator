# 蓝羽翻译 · Bluefeather Translator

Windows 桌面翻译工具，支持划词翻译、截屏翻译、本地 GGUF 模型和兼容 OpenAI Chat Completions 的云端 API。

当前版本 **1.5.2** · 作者 **石帅** · 联系邮箱 **shuaishek@gmail.com**

## 安装

前往 [v1.5.2 发行页面](https://github.com/NumnumnumM/bluefeather-translator/releases/tag/v1.5.2) 下载 `HyMT-Translate-Setup-1.5.2.exe`，在 Windows 10/11 x64 上安装。

- 安装时可选下载 Hy-MT2 1.8B Q4_K_M 模型，约 1.13 GB，也可选择已有的兼容 GGUF 文件。
- 使用云端 API 时可跳过模型下载，在「设置 → 模型与提示词」填写 Base URL、模型 ID 和 API Key。
- 支持直接覆盖更新。安装器会退出后台旧版，保留模型和已保存的设置。
- 关闭主窗口后继续在通知区域运行，可通过图标右键菜单退出。卸载入口位于 Windows「已安装的应用」。

详细操作见 [使用说明](installer/使用说明-在线安装版.txt)。

## 功能

- 选中文字后点击蓝羽图标，即可在选区旁查看译文。浮窗支持调整大小、固定、原译对照与富文本复制。
- 通过主窗口、通知区域菜单或 `Ctrl + Alt + O` 截屏翻译，支持 OCR 原文校正和合并折行。
- 本地模型支持 llama.cpp CPU / Vulkan GPU 推理，可手动加载、重新加载，也可设置空闲释放。
- 支持多套本地或云端翻译配置、自定义提示词模板及术语。模板变量为 `{text}` 和 `{target_language}`。
- 支持流式译文、取消翻译、长文分段、段落对照、历史记录、缓存、收藏、生词卡和 Windows 本地朗读。
- 自动跟随 Windows 浅色或深色主题，提供字体、字号、译文间距和划词按钮大小设置。

## 1.5.2 更新

修复 Qwen-MT-Plus 累计流式返回被重复追加的问题，正确处理内容修正、重复快照及完成消息。普通增量流中的重复词语仍完整保留。旧版缓存自动失效，历史和收藏继续保留。

1.5.1 已修复较长的划词、截屏译文导致浮窗高度测量卡住的问题，并合并流式界面更新。

## 从源码运行

在 Windows x64 上使用带 Tk 的 Python 3.14，进入仓库根目录后运行：

```powershell
python selection_translate/app.py
```

应用代码使用 Python 标准库及 Windows 系统接口。云端文本翻译无需本地模型、llama.cpp 或额外的 Python 包。第一次使用时在设置中配置自己的 API，或按下方说明补齐本地组件。

源码运行时，外部组件放在 `selection_translate` 下：

```text
selection_translate/
  app.py
  assets/translator.ico
  runtime/llama-server.exe        # CPU 运行库，包含配套 DLL
  runtime-vulkan/llama-server.exe # Vulkan 运行库，包含配套 DLL
  model/Hy-MT2-1.8B-Q4_K_M.gguf   # 默认本地模型，或在设置中选择其他文件
  ocr/tesseract.exe              # 截屏 OCR，包含配套 DLL
  ocr/tessdata/eng.traineddata
  ocr/tessdata/chi_sim.traineddata
```

可从已安装的相同版本应用复制完整的 `runtime`、`runtime-vulkan`、`ocr` 文件夹用于开发；模型文件按需准备。本仓库只保存源码、图标、安装脚本与许可文本，运行库和模型分别获取。组件版本和来源见 [第三方组件说明](THIRD_PARTY_NOTICES.md)。

用户设置、API 配置、历史和缓存保存在当前账户的 `%LOCALAPPDATA%\HyMT-Translate`。API Key 通过 Windows 当前账户加密。源码运行会使用该账户已有的应用设置。

## 检查

在 Windows 的仓库根目录运行，检查使用模拟接口和临时数据，无需服务商密钥或模型文件：

```powershell
python probe_cloud_cumulative.py
python probe_streaming_translation.py
python probe_history_cache.py
python probe_model_profiles.py
```

这些检查覆盖累计与增量流、完成帧、取消、富文本、缓存隔离和模型配置的原子保存，不替代实际 Windows 界面及第三方服务联调。

## 构建安装包

在 Windows x64 的 Python 3.14 环境中安装构建依赖，再生成版本资源和程序：

```powershell
python -m pip install -r requirements-build.txt
python create_version_resource.py
python -m PyInstaller --noconfirm HyMT-Translate.spec
```

程序输出在 `dist/HyMT-Translate`。图标已包含在仓库，修改矢量路径后可运行 `python create_translator_icon.py` 重新生成 Windows 图标。

准备以下外部目录用于安装包：

```text
runtime-assets/
  licenses/       # 完整第三方许可，可从仓库 licenses 复制
  runtime/        # llama.cpp CPU 运行库
  runtime-vulkan/ # llama.cpp Vulkan 运行库
  ocr/            # Tesseract、DLL、语言数据和 ocr/licenses
```

使用支持 `WizardStyle=modern dynamic` 和外部下载的 Inno Setup 版本编译 `installer/HyMT-Translate-online.iss`，输出在 `installer/build-online`。安装脚本保留固定 AppId，支持覆盖更新、卸载登记和可选模型下载。`AppBuildDir` 和 `ReleaseDir` 可通过 Inno Setup 预处理参数覆盖。此步骤需要完整的外部组件，仓库不包含模型或运行库二进制。

## 数据与许可

云端模式会将待翻译文字发送给所配置的服务商。截图在本地 OCR 后发送识别文本。历史和缓存可在应用内关闭或清除。

第三方组件的许可、来源和对应文本见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) 及 [licenses](licenses)。这些许可分别适用于对应的第三方组件。本项目尚未指定独立的软件源代码许可。
