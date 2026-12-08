//! Modular 方案 A · 晴空流体 (Fluent Mica) Direct2D modal dialogs & native file pickers.

mod aligned;
mod basic;
mod glossary;
mod history;
mod host;
mod interaction;
mod message;
mod model_manager;

pub use aligned::open_aligned_reading;
pub use basic::{open_profile_name_dialog, open_prompt_dialog, open_source_editor};
pub use glossary::open_glossary_dialog;
pub use history::open_history_dialog;
pub use host::{
    pick_doc_file, pick_exe_files, pick_export_file, pick_gguf_file, pick_glossary_export_file,
    pick_glossary_import_file,
};
pub use interaction::open_interaction_dialog;
pub use message::{confirm_yes_no, show_error, show_info};
pub use model_manager::open_model_manager_dialog;
