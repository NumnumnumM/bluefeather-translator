//! Comprehensive unit & live Win32 RichEdit integration tests for:
//! - Feature #3: Token-level CJK + English inline diff engine (`core::diff`)
//! - Feature #6a: Streaming-safe regular translation Markdown & monospace code renderer (`core::markdown`)
//! - Extended 16-bit `InlineStyle` flags & SQLite JSON roundtrip (`core::rich_text`)
//! - Live Win32 `RichEditBox` rendering of `CODE`, `CODE_BLOCK`, `DIFF_ADD`, `DIFF_DEL`, `STRIKE`
//!   across Dark/Light theme transitions (`ui::richedit`).

use bluefeather_translator::core::diff::{
    compute_inline_diff, render_inline_diff_rich, render_side_by_side_diff_rich, tokenize_diff,
    DiffOp,
};
use bluefeather_translator::core::markdown::{has_markdown_syntax, render_translation_markdown};
use bluefeather_translator::core::rich_text::{InlineStyle, RichText, StyleSpan};
use bluefeather_translator::platform::theme::rgb_to_colorref;
use bluefeather_translator::ui::palette::{DARK_PALETTE, LIGHT_PALETTE};
use bluefeather_translator::ui::richedit::RichEditBox;
use std::time::Instant;

fn span_text(rt: &RichText, span: &StyleSpan) -> String {
    rt.text
        .chars()
        .skip(span.start)
        .take(span.end - span.start)
        .collect()
}

// ---------------------------------------------------------------------------
// 1. Extended InlineStyle & SQLite JSON Roundtrip Tests
// ---------------------------------------------------------------------------

#[test]
fn rich_text_new_style_flags_roundtrip_via_json_and_from_db() {
    assert_eq!(InlineStyle::BOLD.0, 1);
    assert_eq!(InlineStyle::ITALIC.0, 2);
    assert_eq!(InlineStyle::UNDERLINE.0, 4);
    assert_eq!(InlineStyle::HEADING.0, 8);
    assert_eq!(InlineStyle::ACCENT.0, 16);
    assert_eq!(InlineStyle::MUTED.0, 32);
    assert_eq!(InlineStyle::CODE.0, 64);
    assert_eq!(InlineStyle::CODE_BLOCK.0, 128);
    assert_eq!(InlineStyle::DIFF_ADD.0, 256);
    assert_eq!(InlineStyle::DIFF_DEL.0, 512);
    assert_eq!(InlineStyle::STRIKE.0, 1024);
    assert_eq!(InlineStyle::ALL_DISPLAY.0, 2047);

    let text = "代码段 新增内容 删改内容 删除线 组合样式";
    let rt = RichText::new(
        text,
        vec![
            StyleSpan::new(0, 3, InlineStyle::CODE_BLOCK),
            StyleSpan::new(4, 8, InlineStyle::DIFF_ADD),
            StyleSpan::new(9, 13, InlineStyle::DIFF_DEL.union(InlineStyle::STRIKE)),
            StyleSpan::new(14, 17, InlineStyle::STRIKE),
            StyleSpan::new(
                18,
                22,
                InlineStyle::HEADING
                    .union(InlineStyle::BOLD)
                    .union(InlineStyle::CODE),
            ),
        ],
    );

    let json = rt.spans_to_json();
    assert!(json.contains("\"code_block\""));
    assert!(json.contains("\"diff_add\""));
    assert!(json.contains("\"diff_del\""));
    assert!(json.contains("\"strike\""));

    let restored = RichText::from_db(rt.text.clone(), &json, 10_000).expect("from_db roundtrip");
    assert_eq!(restored, rt);
    assert_eq!(span_text(&restored, &restored.spans[0]), "代码段");
    assert_eq!(span_text(&restored, &restored.spans[1]), "新增内容");
    assert_eq!(span_text(&restored, &restored.spans[2]), "删改内容");
    assert_eq!(span_text(&restored, &restored.spans[3]), "删除线");
}

// ---------------------------------------------------------------------------
// 2. Inline Diff Engine Tests (CJK + English + Edge Cases + Large Fallback)
// ---------------------------------------------------------------------------

#[test]
fn inline_diff_handles_cjk_english_insertions_deletions_replacements_identical_and_empty() {
    // Empty inputs
    let (ops_ee, sum_ee) = compute_inline_diff("", "");
    assert!(ops_ee.is_empty());
    assert!(sum_ee.identical);
    assert_eq!(sum_ee.added_tokens, 0);
    assert_eq!(sum_ee.deleted_tokens, 0);

    let (rt_add_only, sum_add_only) = render_inline_diff_rich("", "新增译文 hello");
    assert!(!sum_add_only.identical);
    assert_eq!(sum_add_only.added_tokens, 5); // 4 CJK chars + "hello"
    assert_eq!(sum_add_only.deleted_tokens, 0);
    assert_eq!(rt_add_only.text, "新增译文 hello");
    assert!(rt_add_only
        .spans
        .iter()
        .all(|s| s.styles == InlineStyle::DIFF_ADD));

    let (rt_del_only, sum_del_only) = render_inline_diff_rich("旧译文 world", "");
    assert!(!sum_del_only.identical);
    assert_eq!(sum_del_only.deleted_tokens, 4); // 3 CJK chars + "world"
    assert_eq!(sum_del_only.added_tokens, 0);
    assert_eq!(rt_del_only.text, "旧译文 world");
    assert!(rt_del_only
        .spans
        .iter()
        .all(|s| s.styles == InlineStyle::DIFF_DEL.union(InlineStyle::STRIKE)));

    // Identical mixed text
    let sample = "蓝羽翻译 supports well-known APIs & don't lose formatting.";
    let (left_id, right_id, sum_id) = render_side_by_side_diff_rich(sample, sample);
    assert!(sum_id.identical);
    assert_eq!(sum_id.added_tokens, 0);
    assert_eq!(sum_id.deleted_tokens, 0);
    assert!(left_id.spans.is_empty());
    assert!(right_id.spans.is_empty());

    // Mixed CJK + English replacement: highlights only changed CJK chars & English words
    let before = "该算法可以快速处理 large datasets，don't ignore edge-cases。";
    let after = "该模型可以高效处理 massive datasets，don't ignore corner-cases。";
    let (ops, summary) = compute_inline_diff(before, after);
    let recon_before: String = ops
        .iter()
        .filter_map(|op| match op {
            DiffOp::Equal(s) | DiffOp::Delete(s) => Some(*s),
            DiffOp::Insert(_) => None,
        })
        .collect();
    let recon_after: String = ops
        .iter()
        .filter_map(|op| match op {
            DiffOp::Equal(s) | DiffOp::Insert(s) => Some(*s),
            DiffOp::Delete(_) => None,
        })
        .collect();
    assert_eq!(recon_before, before);
    assert_eq!(recon_after, after);
    assert!(!summary.identical);
    assert_eq!(summary.deleted_tokens, 6); // 算 法 快 速 large edge-cases
    assert_eq!(summary.added_tokens, 6); // 模 型 高 效 massive corner-cases

    // Unified inline diff groups deletions before insertions cleanly
    let (unified, _) = render_inline_diff_rich("我喜欢苹果。", "我喜欢香蕉。");
    assert_eq!(unified.text, "我喜欢苹果香蕉。");
    assert_eq!(unified.spans.len(), 2);
    assert_eq!(span_text(&unified, &unified.spans[0]), "苹果");
    assert_eq!(
        unified.spans[0].styles,
        InlineStyle::DIFF_DEL.union(InlineStyle::STRIKE)
    );
    assert_eq!(span_text(&unified, &unified.spans[1]), "香蕉");
    assert_eq!(unified.spans[1].styles, InlineStyle::DIFF_ADD);

    // Side-by-side keeps exact left/right text with only relevant highlights
    let (left, right, _) = render_side_by_side_diff_rich(before, after);
    assert_eq!(left.text, before);
    assert_eq!(right.text, after);
    assert!(left
        .spans
        .iter()
        .all(|s| s.styles == InlineStyle::DIFF_DEL.union(InlineStyle::STRIKE)));
    assert!(right.spans.iter().all(|s| s.styles == InlineStyle::DIFF_ADD));
    let left_marked: Vec<String> = left.spans.iter().map(|s| span_text(&left, s)).collect();
    let right_marked: Vec<String> = right.spans.iter().map(|s| span_text(&right, s)).collect();
    assert_eq!(left_marked, vec!["算法", "快速", "large", "edge-cases"]);
    assert_eq!(right_marked, vec!["模型", "高效", "massive", "corner-cases"]);
}

#[test]
fn inline_diff_large_over_1500_tokens_falls_back_gracefully_and_fast() {
    // 1. Multi-line >1500 tokens with scattered edits
    let mut lines_before = Vec::with_capacity(140);
    let mut lines_after = Vec::with_capacity(140);
    for i in 0..140 {
        let base = format!("段落 {i}: Bluefeather translator delivers crisp CJK rendering.\n");
        lines_before.push(base.clone());
        if i == 10 || i == 70 || i == 130 {
            lines_after.push(format!(
                "段落 {i}: Bluefeather engine delivers ultra-crisp CJK diffing.\n"
            ));
        } else {
            lines_after.push(base);
        }
    }
    let big_before = lines_before.concat();
    let big_after = lines_after.concat();
    assert!(
        tokenize_diff(&big_before).len() > 1500,
        "test fixture must exceed 1500 tokens"
    );

    let t0 = Instant::now();
    let (left, right, summary) = render_side_by_side_diff_rich(&big_before, &big_after);
    let elapsed = t0.elapsed();
    assert_eq!(left.text, big_before);
    assert_eq!(right.text, big_after);
    assert!(!summary.identical);
    assert!(summary.added_tokens > 0 && summary.deleted_tokens > 0);
    assert!(
        elapsed.as_secs_f32() < 2.0,
        "large multi-line diff fallback took too long: {elapsed:?}"
    );

    // 2. Single-line >1600 tokens with no newlines (exercises sentence/linear fallback)
    let single_before = (0..180)
        .map(|i| format!("这是第{i}句测试文本用于验证大段落性能。"))
        .collect::<String>();
    let single_after = (0..180)
        .map(|i| {
            if i == 0 || i == 90 || i == 179 {
                format!("这是第{i}句优化后的文本用于验证大段落速度。")
            } else {
                format!("这是第{i}句测试文本用于验证大段落性能。")
            }
        })
        .collect::<String>();
    assert!(tokenize_diff(&single_before).len() > 1600);

    let t1 = Instant::now();
    let (ops_s, sum_s) = compute_inline_diff(&single_before, &single_after);
    let elapsed_s = t1.elapsed();
    let rb: String = ops_s
        .iter()
        .filter_map(|op| match op {
            DiffOp::Equal(s) | DiffOp::Delete(s) => Some(*s),
            _ => None,
        })
        .collect();
    let ra: String = ops_s
        .iter()
        .filter_map(|op| match op {
            DiffOp::Equal(s) | DiffOp::Insert(s) => Some(*s),
            _ => None,
        })
        .collect();
    assert_eq!(rb, single_before);
    assert_eq!(ra, single_after);
    assert!(!sum_s.identical);
    assert!(
        elapsed_s.as_secs_f32() < 2.0,
        "large single-line diff fallback took too long: {elapsed_s:?}"
    );
}

// ---------------------------------------------------------------------------
// 3. Regular Translation Markdown & Monospace Code Renderer Tests
// ---------------------------------------------------------------------------

#[test]
fn markdown_renderer_handles_code_blocks_headings_quotes_lists_inline_and_streaming() {
    let md = "\
# 接口说明

> 注意：以下示例保留了 `foo_bar_baz` 与 **重要提示**。

- 第一项：调用 `render_translation_markdown(**x**)` 方法
  - 嵌套子项：支持 *斜体强调* 与 ~~废弃参数~~
1. 初始化配置
2. 启动渲染

```rust
fn calc(a: i32, b: i32) -> i32 {
    // **not bold** and *not italic*
    a * b + 2 * 3 * 4
}
```";

    assert!(has_markdown_syntax(md));
    let rt = render_translation_markdown(md, false);

    // No raw fence or heading hashes or raw bold/strike markers outside code
    assert!(!rt.text.contains("```"));
    assert!(!rt.text.contains("# 接口说明"));
    assert!(!rt.text.contains("~~废弃参数~~"));

    // Headings -> HEADING | BOLD
    assert!(rt.spans.iter().any(|s| {
        span_text(&rt, s) == "接口说明"
            && s.styles.contains(InlineStyle::HEADING)
            && s.styles.contains(InlineStyle::BOLD)
    }));

    // Blockquote -> │ prefix + MUTED | ITALIC
    assert!(rt.text.contains("│ 注意："));
    assert!(rt.spans.iter().any(|s| {
        s.styles.contains(InlineStyle::MUTED) && s.styles.contains(InlineStyle::ITALIC)
    }));

    // Nested bullet list preserves indentation and uses •
    assert!(rt.text.contains("• 第一项："));
    assert!(rt.text.contains("  • 嵌套子项："));
    assert!(rt.text.contains("1. 初始化配置"));

    // Inline code protects **x** from becoming bold!
    let code_span = rt
        .spans
        .iter()
        .find(|s| span_text(&rt, s) == "render_translation_markdown(**x**)")
        .expect("inline code span must protect **x** verbatim");
    assert!(code_span.styles.contains(InlineStyle::CODE));
    assert!(!code_span.styles.contains(InlineStyle::BOLD));

    // Inline italic & strike
    assert!(rt
        .spans
        .iter()
        .any(|s| span_text(&rt, s) == "斜体强调" && s.styles.contains(InlineStyle::ITALIC)));
    assert!(rt
        .spans
        .iter()
        .any(|s| span_text(&rt, s) == "废弃参数" && s.styles.contains(InlineStyle::STRIKE)));

    // Fenced code block preserves language badge (MUTED) + CODE_BLOCK + literal ** and *
    assert!(rt
        .spans
        .iter()
        .any(|s| span_text(&rt, s) == "rust" && s.styles.contains(InlineStyle::MUTED)));
    assert!(rt.text.contains("  // **not bold** and *not italic*"));
    assert!(rt.text.contains("  a * b + 2 * 3 * 4"));
    let code_block_spans: Vec<_> = rt
        .spans
        .iter()
        .filter(|s| s.styles.contains(InlineStyle::CODE_BLOCK))
        .collect();
    assert!(!code_block_spans.is_empty());
    assert!(code_block_spans
        .iter()
        .all(|s| !s.styles.contains(InlineStyle::BOLD) && !s.styles.contains(InlineStyle::ITALIC)));

    // Streaming unclosed fenced code block & dangling inline markers
    let stream_fence = "代码如下：\n```python\ndef f(x):\n    return x ** 2";
    let rt_sf = render_translation_markdown(stream_fence, true);
    assert!(!rt_sf.text.contains("```"));
    assert!(rt_sf.text.contains("python\n  def f(x):\n      return x ** 2"));
    assert!(rt_sf
        .spans
        .iter()
        .any(|s| s.styles.contains(InlineStyle::CODE_BLOCK)));

    let stream_dangling = render_translation_markdown("结果包含 **高亮中", true);
    assert_eq!(stream_dangling.text, "结果包含 高亮中");
    assert!(stream_dangling
        .spans
        .iter()
        .any(|s| span_text(&stream_dangling, s) == "高亮中" && s.styles == InlineStyle::BOLD));

    let stream_backtick = render_translation_markdown("调用 `cargo_test", true);
    assert_eq!(stream_backtick.text, "调用 cargo_test");
    assert!(stream_backtick
        .spans
        .iter()
        .any(|s| span_text(&stream_backtick, s) == "cargo_test" && s.styles == InlineStyle::CODE));

    let stream_bare_fence = render_translation_markdown("准备输出\n```", true);
    assert_eq!(stream_bare_fence.text, "准备输出");
}

#[test]
fn markdown_renderer_leaves_plain_text_math_and_snake_case_completely_untouched() {
    let cases = [
        "普通中文译文，带有标点：你好！  保留空格。",
        "Compute 2 * 3 * 4 = 24 and 2*3*4 = 24 without italicizing.",
        "Identifiers foo_bar_baz, __init__, and max_retry_count stay intact.",
        "Issue #1 and C# are not ATX headings; 10~20 is not strikethrough.",
    ];
    for text in cases {
        assert!(
            !has_markdown_syntax(text),
            "false-positive markdown detection on: {text}"
        );
        let rt = render_translation_markdown(text, false);
        assert_eq!(rt.text, text);
        assert!(rt.spans.is_empty());
        let rt_s = render_translation_markdown(text, true);
        assert_eq!(rt_s.text, text);
        assert!(rt_s.spans.is_empty());
    }
}

// ---------------------------------------------------------------------------
// 4. Live Win32 RichEditBox Integration Test
// ---------------------------------------------------------------------------

#[test]
fn live_win32_richedit_renders_code_diff_strike_and_preserves_across_theme_switch() {
    let _ui_guard = crate::lock_win32_ui();
    use windows::core::w;
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Controls::RichEdit::{
        CFE_AUTOBACKCOLOR, CFE_BOLD, CFE_STRIKEOUT, CHARFORMAT2W, CHARRANGE, EM_EXSETSEL,
        EM_GETCHARFORMAT, SCF_SELECTION,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, SendMessageW, WINDOW_EX_STYLE, WS_POPUP,
    };

    let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
    let parent = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            w!(""),
            WS_POPUP,
            0,
            0,
            420,
            260,
            HWND::default(),
            None,
            hinst,
            None,
        )
        .expect("create hidden Win32 host")
    };

    let mut bx = RichEditBox::create_with_scrollbar(
        parent,
        1201,
        true,
        DARK_PALETTE.card,
        DARK_PALETTE.ink,
        "Microsoft YaHei UI",
        12,
        4,
        false,
    )
    .expect("create RichEditBox");

    // Layout:
    //  0..5   "Plain"   (unstyled)
    //  6..10  "Code"    (CODE)
    // 11..16  "Block"   (CODE_BLOCK)
    // 17..20  "Add"     (DIFF_ADD)
    // 21..24  "Del"     (DIFF_DEL | STRIKE)
    // 25..29  "Head"    (HEADING)
    let rt = RichText::new(
        "Plain Code Block Add Del Head",
        vec![
            StyleSpan::new(6, 10, InlineStyle::CODE),
            StyleSpan::new(11, 16, InlineStyle::CODE_BLOCK),
            StyleSpan::new(17, 20, InlineStyle::DIFF_ADD),
            StyleSpan::new(21, 24, InlineStyle::DIFF_DEL.union(InlineStyle::STRIKE)),
            StyleSpan::new(25, 29, InlineStyle::HEADING),
        ],
    );
    bx.set_rich_text(&rt);
    assert_eq!(bx.get_text(), rt.text);

    let query_cf = |hwnd: HWND, cp: i32| unsafe {
        let cr = CHARRANGE {
            cpMin: cp,
            cpMax: cp + 1,
        };
        SendMessageW(
            hwnd,
            EM_EXSETSEL,
            WPARAM(0),
            LPARAM(&cr as *const CHARRANGE as isize),
        );
        let mut cf = CHARFORMAT2W::default();
        cf.Base.cbSize = std::mem::size_of::<CHARFORMAT2W>() as u32;
        SendMessageW(
            hwnd,
            EM_GETCHARFORMAT,
            WPARAM(SCF_SELECTION as usize),
            LPARAM(&mut cf as *mut CHARFORMAT2W as isize),
        );
        cf
    };

    let face_name = |cf: &CHARFORMAT2W| -> String {
        let end = cf
            .Base
            .szFaceName
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(cf.Base.szFaceName.len());
        String::from_utf16_lossy(&cf.Base.szFaceName[..end])
    };

    // --- Verify Dark Theme Formatting ---
    let plain_dark = query_cf(bx.hwnd, 1);
    assert_eq!(plain_dark.Base.dwEffects.0 & CFE_STRIKEOUT.0, 0);

    let code_dark = query_cf(bx.hwnd, 7);
    assert_eq!(face_name(&code_dark), "Consolas");
    assert_eq!(
        code_dark.Base.dwEffects.0 & CFE_AUTOBACKCOLOR.0,
        0,
        "CODE must have explicit tinted crBackColor"
    );

    let block_dark = query_cf(bx.hwnd, 12);
    assert_eq!(face_name(&block_dark), "Consolas");
    assert!(
        block_dark.Base.yHeight < 12 * 20,
        "CODE_BLOCK height ({}) should be ~92% of body (240 twips)",
        block_dark.Base.yHeight
    );
    assert_eq!(block_dark.Base.dwEffects.0 & CFE_AUTOBACKCOLOR.0, 0);

    let add_dark = query_cf(bx.hwnd, 18);
    assert_eq!(add_dark.Base.crTextColor.0, rgb_to_colorref(0x6EE7B7));
    assert_eq!(add_dark.crBackColor.0, rgb_to_colorref(0x153B2B));
    assert_eq!(add_dark.Base.dwEffects.0 & CFE_STRIKEOUT.0, 0);

    let del_dark = query_cf(bx.hwnd, 22);
    assert_eq!(del_dark.Base.crTextColor.0, rgb_to_colorref(0xFDA4AF));
    assert_eq!(del_dark.crBackColor.0, rgb_to_colorref(0x441B22));
    assert_ne!(
        del_dark.Base.dwEffects.0 & CFE_STRIKEOUT.0,
        0,
        "DIFF_DEL must render strikethrough"
    );

    let head_dark = query_cf(bx.hwnd, 26);
    assert_ne!(head_dark.Base.dwEffects.0 & CFE_BOLD.0, 0);
    assert_eq!(head_dark.Base.yHeight, (12 + 2) * 20);

    // --- Switch to Light Theme + 14pt Font via update_appearance ---
    bx.update_appearance(
        LIGHT_PALETTE.card,
        LIGHT_PALETTE.ink,
        "Microsoft YaHei UI",
        14,
        8,
    );

    let code_light = query_cf(bx.hwnd, 7);
    assert_eq!(face_name(&code_light), "Consolas");
    assert_eq!(code_light.crBackColor.0, rgb_to_colorref(0xEEF2F7));

    let block_light = query_cf(bx.hwnd, 12);
    assert_eq!(face_name(&block_light), "Consolas");
    assert_eq!(block_light.crBackColor.0, rgb_to_colorref(0xF1F5F9));
    assert!(
        block_light.Base.yHeight < 14 * 20 && block_light.Base.yHeight >= 12 * 20,
        "CODE_BLOCK height ({}) must rescale cleanly with 14pt font",
        block_light.Base.yHeight
    );

    let add_light = query_cf(bx.hwnd, 18);
    assert_eq!(add_light.Base.crTextColor.0, rgb_to_colorref(0x116329));
    assert_eq!(add_light.crBackColor.0, rgb_to_colorref(0xDAFBE1));

    let del_light = query_cf(bx.hwnd, 22);
    assert_eq!(del_light.Base.crTextColor.0, rgb_to_colorref(0xB91C1C));
    assert_eq!(del_light.crBackColor.0, rgb_to_colorref(0xFFE4E6));
    assert_ne!(
        del_light.Base.dwEffects.0 & CFE_STRIKEOUT.0,
        0,
        "DIFF_DEL strikethrough must survive update_appearance"
    );

    // Switching back to plain text must reset strikeout and backcolor cleanly
    bx.set_plain("Clean plain text after diff");
    let after_plain = query_cf(bx.hwnd, 2);
    assert_eq!(after_plain.Base.dwEffects.0 & CFE_STRIKEOUT.0, 0);
    assert_ne!(after_plain.Base.dwEffects.0 & CFE_AUTOBACKCOLOR.0, 0);

    unsafe {
        let _ = DestroyWindow(parent);
    }
}
