"""Inline settings for the local model, cloud API, and shared translation instructions."""

from dataclasses import replace
from pathlib import Path
from queue import Empty, SimpleQueue
from threading import Event, Thread
import tkinter as tk
from tkinter import filedialog, messagebox, ttk

from cloud_backend import CloudBackend
from glossary_dialog import open_glossary_dialog
from inference_settings import INFERENCE_DEVICES
from local_engine import MODEL_FILE
from model_dialog import _local_model_choices, open_prompt_dialog
from model_settings import cloud_provider_origin, validate_cloud_settings
from profile_dialog import open_profile_name_dialog
from settings_widgets import settings_card, settings_label
from translation_backend import TranslationCancelled, TranslationError


_SOURCES = {"local": "本地模型", "cloud": "云端 API"}
_LOCAL_STATES = {
    "idle": ("模型待加载", "加载模型", "muted"),
    "ready": ("本地模型已就绪", "重新加载", "success"),
    "missing": ("本地模型文件缺失", "加载模型", "error"),
    "loading": ("正在加载本地模型…", "正在加载…", "muted"),
    "failed": ("本地模型加载失败", "重试加载", "error"),
}
_ENTRY = "SettingsModel.TEntry"
_LINK = "SettingsModel.Link.TButton"
_SEGMENT_SHELL = "SettingsModel.Segment.TFrame"
_SEGMENT_SELECTED = "SettingsModel.SegmentSelected.TButton"
_SEGMENT_IDLE = "SettingsModel.SegmentIdle.TButton"


class ModelSettingsPanel(tk.Frame):
    def __init__(self, parent, app):
        super().__init__(parent, bg=app.colors["base"])
        self.app = app
        self.px, self.colors = app._px, app.colors
        self.directory = Path(app.engine.directory).absolute() / "model"
        self.bundled = self.directory / MODEL_FILE
        self.model_choices = _local_model_choices(self.directory, self.bundled)
        self.backend = tk.StringVar(self)
        self.local_model = tk.StringVar(self)
        self.device = tk.StringVar(self, INFERENCE_DEVICES[app.inference_device])
        self.cloud_url = tk.StringVar(self)
        self.cloud_model = tk.StringVar(self)
        self.cloud_key = tk.StringVar(self)
        self._saved = None
        self._unreadable_key = False
        self._test_cancel = None
        self._test_timer = None
        self._status_color = "muted"
        self._local_state_color = "muted"
        self._build_profile_card()
        self._build_source_card()
        self._build_shared_card()
        self.refresh_theme()
        self.refresh_settings()
        self.bind("<Destroy>", self._destroyed)
        self.local_model.trace_add("write", self._model_edited)
        self.device.trace_add("write", self._model_edited)
        for variable in (self.cloud_url, self.cloud_model, self.cloud_key):
            variable.trace_add("write", self._cloud_edited)

    def _build_profile_card(self):
        px, ui = self.px, self.app.ui
        card = settings_card(self, self.app, padding=(16, 10))
        card.pack(fill="x", pady=(0, px(12)))
        card.columnconfigure(0, weight=1)
        self._label(card, "翻译配置", bold=True).grid(row=0, column=0, sticky="w", pady=(0, px(6)))
        self.profile_choice = tk.StringVar(self)
        self.profile_picker = ttk.Combobox(
            card, textvariable=self.profile_choice, state="readonly", style="Win.TCombobox",
            width=1, font=(ui.font, 10), postcommand=self.refresh_profiles,
        )
        self.profile_picker.grid(row=1, column=0, sticky="ew")
        self.profile_picker.bind("<<ComboboxSelected>>", self._choose_profile)
        for column, (label, command) in enumerate((
            ("另存为", self._save_as_profile), ("重命名", self._rename_profile), ("删除", self._delete_profile),
        ), start=1):
            ui.button(card, label, command, primary=False, compact=True).grid(
                row=1, column=column, sticky="e", padx=(px(7), 0),
            )
        self.refresh_profiles()

    def refresh_profiles(self):
        self.profile_picker.configure(values=self.app.profiles.names())
        self.profile_choice.set(self.app.profiles.active_name)

    def has_unsaved_changes(self):
        saved = self.app.model_settings
        selected = self.model_choices.get(self.local_model.get()) or self.bundled
        configured = saved.model_path or self.bundled
        return (
            self.backend.get() != saved.backend or selected != configured
            or self.device.get() != INFERENCE_DEVICES[self.app.inference_device]
            or self.cloud_url.get() != saved.cloud.base_url or self.cloud_model.get() != saved.cloud.model
            or self.cloud_key.get() != saved.cloud.api_key
            or self._unreadable_key != saved.cloud.credential_unavailable
        )

    def _confirm_profile_switch(self):
        if not self.has_unsaved_changes():
            return True
        answer = messagebox.askyesnocancel(
            "切换翻译配置", "当前配置有未保存的修改，是否保存后切换？\n选择“否”将放弃这些修改。", parent=self.app.root,
        )
        return self.save() if answer else answer is False

    def _apply_profile(self, name):
        profile = self.app.profiles.get(name)
        self.app.apply_model_settings(profile.settings, inference_device=profile.inference_device, profile_name=name)
        self.refresh_settings(force=True)
        self.refresh_profiles()

    def _choose_profile(self, _event=None):
        chosen = self.profile_choice.get()
        self.profile_choice.set(self.app.profiles.active_name)
        if chosen == self.app.profiles.active_name or not self._confirm_profile_switch():
            return
        self.cancel_connection_check()
        try:
            self._apply_profile(chosen)
        except (ValueError, RuntimeError) as error:
            self._set_feedback(str(error))
        except OSError:
            self._set_feedback("无法切换配置，请检查应用数据目录。")
        else:
            self._set_feedback(f"已切换到“{chosen}”。", "success")

    def _save_as_profile(self):
        def save(name):
            if any(name.casefold() == previous.casefold() for previous in self.app.profiles.names()):
                raise ValueError("已有同名配置，请使用其他名称。")
            if not self.save(profile_name=name):
                raise ValueError(self.status.cget("text"))
            self.refresh_profiles()

        open_profile_name_dialog(self.app, "另存为翻译配置", "", save)

    def _rename_profile(self):
        def rename(name):
            self.app.profiles.rename(name)
            self.refresh_profiles()

        open_profile_name_dialog(self.app, "重命名翻译配置", self.app.profiles.active_name, rename)

    def _delete_profile(self):
        profiles = self.app.profiles
        if len(profiles.names()) == 1:
            self._set_feedback("请至少保留一套翻译配置。")
            return
        name = profiles.active_name
        if not messagebox.askyesno("删除翻译配置", f"删除“{name}”？", parent=self.app.root):
            return
        if not self._confirm_profile_switch():
            return
        next_name = next(value for value in profiles.names() if value != name)
        try:
            self._apply_profile(next_name)
            profiles.delete(name)
        except (ValueError, RuntimeError) as error:
            self._set_feedback(str(error))
        except OSError:
            self._set_feedback("无法删除配置，请检查应用数据目录。")
        else:
            self.refresh_profiles()
            self._set_feedback(f"已删除“{name}”。", "success")

    def _label(self, parent, text, **kwargs):
        return settings_label(parent, self.app, text, card=True, **kwargs)

    def _divider(self, parent):
        return tk.Frame(parent, bg=self.colors["border"], height=max(1, self.px(1)))

    def _build_source_card(self):
        px = self.px
        card = settings_card(self, self.app)
        card.pack(fill="x", pady=(0, px(14)))
        card.columnconfigure(0, weight=1)
        self._label(card, "模型来源", size=11, bold=True).grid(row=0, column=0, sticky="w")

        source_row = tk.Frame(card, bg=self.colors["surface"])
        source_row.grid(row=1, column=0, sticky="ew", pady=(px(8), px(12)))
        segments = ttk.Frame(source_row, style=_SEGMENT_SHELL, padding=px(3))
        segments.pack(side="left")
        self.source_buttons = {}
        for source, label in _SOURCES.items():
            button = ttk.Button(
                segments, text=label, width=13, cursor="hand2",
                style=_SEGMENT_IDLE, command=lambda source=source: self.select_backend(source),
            )
            button.pack(side="left", fill="both")
            self.source_buttons[source] = button
        self.source_hint = self._label(source_row, "", size=9, muted=True)
        self.source_hint.pack(side="right")
        self._divider(card).grid(row=2, column=0, sticky="ew", pady=(0, px(8)))

        self.local_fields = self._build_local_fields(card)
        self.cloud_fields = self._build_cloud_fields(card)
        self.status = self._label(card, "", size=9, muted=True)
        self.status.configure(justify="left", anchor="w")
        self.status.grid(row=4, column=0, sticky="ew", pady=(px(4), 0))
        self.status.grid_remove()

        def wrap_status(event):
            width = max(px(100), event.width - px(32))
            for label in (self.status, self.cloud_help):
                if int(label.cget("wraplength")) != width:
                    label.configure(wraplength=width)

        card.bind("<Configure>", wrap_status, add="+")

    def _build_local_fields(self, card):
        px, ui, c = self.px, self.app.ui, self.colors
        form = tk.Frame(card, bg=c["surface"])
        form.columnconfigure(1, weight=1)
        self._label(form, "模型文件").grid(row=0, column=0, sticky="w", padx=(0, px(14)))
        self.local_picker = ttk.Combobox(
            form, textvariable=self.local_model, state="readonly", style="Win.TCombobox",
            height=9, width=1, font=(ui.font, 10), postcommand=self._refresh_local_choices,
        )
        self.local_picker.grid(row=0, column=1, sticky="ew")
        ui.button(form, "浏览…", self._browse, primary=False, compact=True).grid(
            row=0, column=2, sticky="e", padx=(px(8), 0),
        )
        self.path_hint = tk.StringVar(self)
        path = tk.Entry(
            form, textvariable=self.path_hint, state="readonly", width=1, font=(ui.font, 9), relief="flat", bd=0,
            readonlybackground=c["surface"], fg=c["muted"], selectbackground=c["selection"],
            selectforeground=c["selection_ink"], highlightthickness=0,
        )
        path.grid(row=1, column=1, columnspan=2, sticky="ew", pady=(px(4), px(7)))
        self._label(form, "推理设备").grid(row=2, column=0, sticky="w", padx=(0, px(14)))
        device = ttk.Combobox(
            form, textvariable=self.device, values=tuple(INFERENCE_DEVICES.values()), state="readonly",
            style="Win.TCombobox", width=16, font=(ui.font, 10),
        )
        device.grid(row=2, column=1, sticky="w")

        actions = tk.Frame(form, bg=c["surface"])
        actions.grid(row=3, column=0, columnspan=3, sticky="ew", pady=(px(9), 0))
        self.local_state = tk.StringVar(self)
        state = tk.Entry(
            actions, textvariable=self.local_state, state="readonly", width=1, font=(ui.font, 9), relief="flat",
            bd=0, readonlybackground=c["surface"], fg=c["muted"], highlightthickness=0,
            selectbackground=c["selection"], selectforeground=c["selection_ink"], takefocus=False,
        )
        self.local_state_line = state
        self.local_save_button = ui.button(actions, "保存", self.save, compact=True)
        self.local_save_button.pack(side="right")
        self.load_button = ui.button(actions, "加载模型", self._load, primary=False, compact=True, icon="reload")
        self.load_button.pack(side="right", padx=(px(8), px(8)))
        state.pack(side="left", fill="x", expand=True)
        return form

    def _build_cloud_fields(self, card):
        px, ui = self.px, self.app.ui
        form = tk.Frame(card, bg=self.colors["surface"])
        form.columnconfigure(1, weight=1)
        fields = (("服务地址", self.cloud_url), ("模型 ID", self.cloud_model), ("API 密钥", self.cloud_key))
        for row, (title, variable) in enumerate(fields):
            self._label(form, title).grid(row=row, column=0, sticky="w", padx=(0, px(14)), pady=(0, px(7)))
            entry = ttk.Entry(
                form, textvariable=variable, show="●" if variable is self.cloud_key else "",
                width=1, font=(ui.font, 10), style=_ENTRY,
            )
            entry.grid(row=row, column=1, columnspan=1 if row == 2 else 3, sticky="ew", pady=(0, px(7)))
            if row == 2:
                self.key_entry = entry

        self.test_button = ui.button(form, "测试连接", self.test_connection, primary=False, compact=True)
        self.test_button.grid(row=2, column=2, sticky="ns", padx=(px(8), 0), pady=(0, px(7)))
        self.save_button = ui.button(form, "保存", self.save, compact=True)
        self.save_button.grid(row=2, column=3, sticky="ns", padx=(px(8), 0), pady=(0, px(7)))
        help_text = "云端翻译会发送待译文字和提示词。截屏图片仍在本机识别。"
        self.cloud_help = self._label(form, help_text, size=9, muted=True)
        self.cloud_help.configure(justify="left", anchor="w")
        self.cloud_help.grid(row=4, column=0, columnspan=4, sticky="ew", pady=(px(4), 0))
        self.clear_key_button = ttk.Button(
            form, text="清除密钥", command=self._clear_key, cursor="hand2", style=_LINK,
        )
        self.clear_key_button.grid(row=3, column=0, columnspan=4, sticky="e")
        return form

    def _build_shared_card(self):
        px = self.px
        card = settings_card(self, self.app, padding=(16, 7))
        card.pack(fill="x")
        card.columnconfigure(1, weight=1)
        self._label(card, "翻译提示词", bold=True).grid(row=0, column=0, sticky="w", padx=(0, px(18)))
        self.prompt_hint = self._label(card, "", size=9, muted=True)
        self.prompt_hint.grid(row=0, column=1, sticky="w")
        self._shared_button(card, "编辑模板", lambda: open_prompt_dialog(self.app), row=0)
        self._divider(card).grid(row=1, column=0, columnspan=3, sticky="ew", pady=(px(2), px(2)))
        self._label(card, "术语表", bold=True).grid(row=2, column=0, sticky="w", padx=(0, px(18)))
        self._label(card, "管理固定译法和保留原文的词条", size=9, muted=True).grid(row=2, column=1, sticky="w")
        self._shared_button(card, "管理术语", self._open_glossary, row=2)

    def _shared_button(self, parent, text, command, *, row):
        ttk.Button(parent, text=text, command=command, cursor="hand2", style=_LINK).grid(
            row=row, column=2, sticky="e", pady=self.px(3),
        )

    def _open_glossary(self):
        open_glossary_dialog(self.app, self.app.glossary, self.app._set_glossary)

    def select_backend(self, backend):
        """Display a draft source until the user explicitly saves the settings."""
        if backend == self.backend.get():
            return
        self.cancel_connection_check()
        self.backend.set(backend)
        self._show_backend()

    def _show_backend(self):
        cloud = self.backend.get() == "cloud"
        shown, hidden = (self.cloud_fields, self.local_fields) if cloud else (self.local_fields, self.cloud_fields)
        hidden.grid_remove()
        shown.grid(row=3, column=0, sticky="ew")
        for source, button in self.source_buttons.items():
            button.configure(style=_SEGMENT_SELECTED if source == self.backend.get() else _SEGMENT_IDLE)
        self._refresh_source_hint()
        self._set_feedback("")
        if cloud:
            self._show_key_action()
        else:
            self.refresh_model_state()

    def refresh_settings(self, *, force=False):
        """Refresh committed values without discarding the other source's draft."""
        if force:
            self.cancel_connection_check()
        settings, previous = self.app.model_settings, self._saved
        self._saved = settings
        if force or previous is None or settings.model_path != previous.model_path:
            self._pick_model(settings.model_path)
        if force or previous is None or settings.cloud != previous.cloud:
            self._set_cloud_fields(settings.cloud)
        if force:
            self.device.set(INFERENCE_DEVICES[self.app.inference_device])
        if force or previous is None or settings.backend != previous.backend:
            self.select_backend(settings.backend)
        self.refresh_profiles()
        self._refresh_source_hint()
        self.refresh_prompt()
        self.refresh_model_state()

    def _refresh_source_hint(self):
        source = self.backend.get()
        if source != self.app.model_settings.backend:
            text = "保存后切换"
        else:
            text = "OpenAI 兼容接口" if source == "cloud" else "GGUF 模型"
        self.source_hint.configure(text=text)

    def refresh_prompt(self):
        self.prompt_hint.configure(text="自定义模板" if self.app.model_settings.prompt_template else "默认模板")

    def refresh_model_state(self):
        if self.backend.get() != "local":
            return
        selected = self.model_choices.get(self.local_model.get()) or self.bundled
        configured = self.app.model_settings.model_path or self.bundled
        dirty = (selected != configured
                 or self.device.get() != INFERENCE_DEVICES[self.app.inference_device])
        state = self.app.model_state if self.app.model_settings.backend == "local" else "idle"
        text, action, role = _LOCAL_STATES.get(state, _LOCAL_STATES["idle"])
        if self.app.model_settings.backend != "local":
            text, role = "保存后启用本地模型", "muted"
        elif dirty:
            text, role = "保存后应用模型与设备设置", "muted"
        elif self.app.pending_model_job is not None:
            text, role = "当前翻译完成后将加载模型", "muted"
        elif state == "ready":
            model = self.app.engine.active_model()
            if model is not None:
                text += f" · {self.app._model_label(Path(model))}"
        self._local_state_color = role
        self.local_state_line.configure(fg=self.colors[role])
        self.local_state.set(text)
        self.load_button.configure(text=action)
        can_load = (self.app.model_settings.backend == "local" and not dirty and state in ("idle", "ready", "failed")
                    and self.app.pending_model_job is None)
        self.load_button.state(["!disabled" if can_load else "disabled"])

    def _pick_model(self, path):
        if path is not None:
            path = Path(path)
        if path == self.bundled:
            path = None
        label = next((name for name, candidate in self.model_choices.items() if candidate == path), None)
        if label is None:
            label = path.name if path.parent == self.directory else f"{path.name}（外部）"
            if label in self.model_choices:
                label = str(path)
            self.model_choices[label] = path
        self.local_picker.configure(values=tuple(self.model_choices))
        self.local_model.set(label)
        self._update_path_hint()

    def _refresh_local_choices(self):
        for label, path in _local_model_choices(self.directory, self.bundled).items():
            if label not in self.model_choices:
                self.model_choices[label] = path
        self.local_picker.configure(values=tuple(self.model_choices))
        self._update_path_hint()

    def _browse(self):
        current = self.model_choices.get(self.local_model.get()) or self.bundled
        start = current.parent
        if not start.is_dir():
            start = self.directory if self.directory.is_dir() else self.directory.parent
        file = filedialog.askopenfilename(
            parent=self.app.root, title="选择本地 GGUF 模型", initialdir=start,
            filetypes=[("GGUF 模型", "*.gguf"), ("所有文件", "*.*")],
        )
        if file:
            self._pick_model(Path(file).absolute())

    def _update_path_hint(self):
        model = self.model_choices.get(self.local_model.get()) or self.bundled
        self.path_hint.set(str(model) if model.is_file() else "模型文件不可用。可点击「浏览…」选择 GGUF 文件。")

    def _model_edited(self, *_args):
        self._update_path_hint()
        if self.backend.get() == "local":
            self._set_feedback("")
            self.refresh_model_state()

    def _load(self):
        self.app._model_action()
        self.refresh_model_state()

    def _set_feedback(self, text, color="error"):
        self._status_color = color
        self.status.configure(text=text, fg=self.colors[color])
        if text:
            self.status.grid()
        else:
            self.status.grid_remove()

    def _show_key_action(self):
        if self.cloud_key.get() or self._unreadable_key:
            self.clear_key_button.grid()
        else:
            self.clear_key_button.grid_remove()
        if self._unreadable_key and not self.cloud_key.get().strip():
            self._set_feedback("此前保存的 API 密钥无法读取，请重新填写或清除密钥。")

    def _cloud_edited(self, *_args):
        self.cancel_connection_check()
        if self.backend.get() == "cloud":
            self._set_feedback("")
            self._show_key_action()

    def _set_cloud_fields(self, cloud):
        self._unreadable_key = cloud.credential_unavailable
        for variable, value in ((self.cloud_url, cloud.base_url), (self.cloud_model, cloud.model),
                                (self.cloud_key, cloud.api_key)):
            if variable.get() != value:
                variable.set(value)
        if self.backend.get() == "cloud":
            self._show_key_action()

    def _clear_key(self):
        self._unreadable_key = False
        self.cloud_key.set("")
        self.key_entry.focus_set()

    def _configured_cloud(self, *, validate=True):
        saved = self.app.model_settings.cloud
        cloud = replace(saved,
            base_url=self.cloud_url.get(), model=self.cloud_model.get(), api_key=self.cloud_key.get(),
            credential_unavailable=self._unreadable_key and not self.cloud_key.get().strip(),
        )
        if validate:
            cloud = validate_cloud_settings(cloud)
        key = cloud.api_key.strip(" ")
        if (key and key == saved.api_key and saved.base_url
                and cloud_provider_origin(cloud.base_url) != cloud_provider_origin(saved.base_url)):
            self._clear_key()
            raise ValueError("服务地址已更换。请为新服务填写 API 密钥，无需认证时可留空。")
        return cloud

    def save(self, *, profile_name=None):
        self.cancel_connection_check()
        settings = self.app.model_settings
        backend = self.backend.get()
        try:
            model = self.model_choices.get(self.local_model.get())
            if backend == "cloud":
                updated = replace(settings, backend="cloud", model_path=model, cloud=self._configured_cloud())
            else:
                if model is not None and (model.suffix.casefold() != ".gguf" or not model.is_file()):
                    self.local_picker.focus_set()
                    raise ValueError("模型文件不可用，请选择存在的 GGUF 文件。")
                updated = replace(settings, backend="local", model_path=model, cloud=self._configured_cloud(validate=False))
            preferred = next(key for key, label in INFERENCE_DEVICES.items() if label == self.device.get())
            device_saved = self.app.apply_model_settings(updated, inference_device=preferred, profile_name=profile_name)
        except OSError:
            self._set_feedback("无法保存模型设置，请检查应用数据目录。")
            return False
        except (ValueError, RuntimeError) as error:
            self._set_feedback(str(error))
            return False
        if backend == "local":
            if not device_saved:
                self._set_feedback("模型已保存，推理设备保存失败。请检查应用数据目录后重试。")
                return False
            self._update_path_hint()
            self.refresh_model_state()
        else:
            self._set_cloud_fields(updated.cloud)
        self._set_feedback("已保存云端 API 设置。" if backend == "cloud" else "已保存本地模型设置。", "success")
        self.refresh_profiles()
        return True

    def test_connection(self):
        self.cancel_connection_check()
        try:
            cloud = self._configured_cloud()
            client = CloudBackend(cloud.base_url, cloud.model, cloud.api_key)
        except ValueError as error:
            self._set_feedback(str(error))
            return
        cancelled, results = Event(), SimpleQueue()
        self._test_cancel = cancelled
        self.test_button.state(["disabled"])
        self._set_feedback("正在发送测试消息…", "muted")

        def worker():
            try:
                client.test_connection(cancelled=cancelled.is_set)
            except TranslationCancelled:
                return
            except TranslationError as error:
                results.put(str(error))
            except Exception:
                results.put("无法测试云端 API，请检查服务地址后重试。")
            else:
                results.put(None)

        def poll():
            self._test_timer = None
            try:
                error = results.get_nowait()
            except Empty:
                self._test_timer = self.after(80, poll)
                return
            self._test_cancel = None
            self.test_button.state(["!disabled"])
            if error:
                self._set_feedback(error)
            else:
                self._set_feedback("连接成功，模型已返回测试响应。", "success")

        Thread(target=worker, name="cloud-connection-test", daemon=True).start()
        self._test_timer = self.after(80, poll)

    def _stop_test(self):
        if self._test_cancel is not None:
            self._test_cancel.set()
            self._test_cancel = None
        if self._test_timer is not None:
            self.after_cancel(self._test_timer)
            self._test_timer = None

    def cancel_connection_check(self):
        if self._test_cancel is not None:
            self._stop_test()
            self.test_button.state(["!disabled"])
            self._set_feedback("")

    def _destroyed(self, event):
        if event.widget is self:
            self._stop_test()

    def refresh_theme(self):
        ui, c, px = self.app.ui, self.colors, self.px
        style = ui.style
        style.layout(_ENTRY, [("Win.Combo.field", {"sticky": "nsew", "children": [
            ("Entry.textarea", {"sticky": "nsew"}),
        ]})])
        style.configure(_ENTRY, foreground=c["ink"], insertcolor=c["ink"],
                        selectbackground=c["selection"], selectforeground=c["selection_ink"])
        style.layout(_LINK, [("Button.padding", {"sticky": "nsew", "children": [
            ("Button.focus", {"sticky": "nsew", "children": [("Button.label", {"sticky": "nsew"})]}),
        ]})])
        style.configure(_LINK, foreground=c["accent_text"], background=c["surface"],
                        font=(ui.font, 9), padding=(px(7), px(4)))
        style.map(_LINK, background=[("pressed", c["pressed"]), ("active", c["hover"])])
        if "SettingsModel.Segment.shell" not in style.element_names():
            radius = max(3, px(5))
            size = radius * 2 + px(34)

            def rounded(fill, border, background):
                return ui._rounded_image(fill, border, radius, size, background=background)

            shell = "SettingsModel.Segment.shell"
            style.element_create(shell, "image", rounded(c["layer"], c["border"], c["surface"]), border=radius + 1,
                                 sticky="nsew", width=0, height=0)
            style.layout(_SEGMENT_SHELL, [(shell, {"sticky": "nsew", "children": [
                ("Frame.padding", {"sticky": "nsew"}),
            ]})])
            style.configure(_SEGMENT_SHELL, background=c["surface"])
            for name, fill, fg, weight in (
                (_SEGMENT_SELECTED, c["settings_selected"], c["settings_selected_ink"], "bold"),
                (_SEGMENT_IDLE, c["layer"], c["muted"], "normal"),
            ):
                element = name.removesuffix(".TButton") + ".background"
                style.element_create(
                    element, "image", rounded(fill, fill, c["layer"]), ("focus", rounded(fill, c["accent"], c["layer"])),
                    ("active", rounded(c["hover"], c["hover"], c["layer"])), border=radius + 1,
                    sticky="nsew", width=0, height=0,
                )
                style.layout(name, [(element, {"sticky": "nsew", "children": [
                    ("Button.padding", {"sticky": "nsew", "children": [("Button.label", {"sticky": "nsew"})]}),
                ]})])
                style.configure(name, foreground=fg, background=c["layer"], font=(ui.font, 10, weight),
                                padding=(px(8), px(4)), anchor="center")
        self.status.configure(fg=c[self._status_color])
        self.local_state_line.configure(fg=c[self._local_state_color])
