//! Modular 方案 A · 晴空流体 (Fluent Mica) Direct2D modal dialogs & native file pickers.

mod aligned;
mod basic;
mod compare;
mod glossary;
mod history;
mod host;
mod interaction;
mod message;
mod model_manager;
mod model_picker;
pub mod preview;
mod updater;
mod vocab;

pub use aligned::open_aligned_reading;
pub use basic::{open_profile_name_dialog, open_prompt_dialog, open_source_editor};
pub use compare::{
    open_compare_dialog, open_compare_dialog_with_events, CompareEvent, CompareUpdate,
};
pub use glossary::open_glossary_dialog;
pub use history::open_history_dialog;
pub use host::{
    pick_anki_export_file, pick_doc_file, pick_exe_files, pick_export_file, pick_gguf_file,
    pick_glossary_export_file, pick_glossary_import_file, pick_image_or_doc_file,
};
pub use interaction::{
    open_interaction_dialog, open_interaction_dialog_with_spotlight, record_live_hotkey,
    F12_RESERVED_ERROR, HOTKEY_RECORDER_HINT,
};
pub use message::{confirm_yes_no, show_error, show_info};
pub use model_manager::open_model_manager_dialog;
pub use model_picker::open_cloud_model_picker_dialog;
pub use preview::PreviewDialog;
pub use updater::{
    open_update_dialog, open_update_mirror_dialog, open_update_status_dialog, short_mirror_label,
    UpdateDialogOutcome, UpdateStatusAction, UpdateStatusKind,
};
pub use vocab::open_vocab_review_dialog;
