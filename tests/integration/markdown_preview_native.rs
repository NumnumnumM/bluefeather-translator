//! Comprehensive unit & live Win32 RichEdit integration tests for Layer 1:
//! - Extended `InlineStyle` bits (`MATH`, `SUP`, `SUB`, `LINK`) & DB/JSON roundtrip
//! - LaTeX math protection (never corrupting `*`/`_` inside formulas or environments)
//! - Currency safety (`$100`, `$50 to $80`) & streaming unclosed math safety
//! - Layer 1 Unicode Math Prettier (Greek, operators, `\frac`, `\sqrt`, `\text`, `^`, `_`, accents)
//! - Extended Markdown polish (H1–H6, links/images, `__bold__`, `_italic_`, `***bold italic***`,
//!   `+ ` bullets, GFM task lists, aligned CJK/math GFM pipe tables)
//! - Exported detection helpers (`has_markdown_syntax`, `has_rich_preview_content`,
//!   `has_complex_formula_or_table`)
//! - Live Win32 `RichEditBox` formatting (`Cambria Math`, `yOffset` sup/sub, underlined accent links,
//!   Dark↔Light theme switch, `set_plain` offset reset, and `StreamRevealer` compatibility).

use bluefeather_translator::core::markdown::{
    has_complex_formula_or_table, has_markdown_syntax, has_rich_preview_content,
    render_translation_markdown,
};
use bluefeather_translator::core::rich_text::{InlineStyle, RichText, StyleSpan};
use bluefeather_translator::platform::theme::rgb_to_colorref;
use bluefeather_translator::ui::palette::{DARK_PALETTE, LIGHT_PALETTE};
use bluefeather_translator::ui::richedit::{RichEditBox, StreamRevealer};

fn span_text(rt: &RichText, span: &StyleSpan) -> String {
    rt.text
        .chars()
        .skip(span.start)
        .take(span.end - span.start)
        .collect()
}

fn find_span<'a>(rt: &'a RichText, needle: &str, required: InlineStyle) -> Option<&'a StyleSpan> {
    rt.spans
        .iter()
        .find(|s| span_text(rt, s) == needle && s.styles.contains(required))
}

// ---------------------------------------------------------------------------
// 1. Extended InlineStyle Bits & RichText Roundtrip
// ---------------------------------------------------------------------------

#[test]
fn rich_text_new_layer1_bits_preserve_existing_11_bits_and_roundtrip() {
    // Existing 11 bits must remain 100% identical
    assert_eq!(InlineStyle::BOLD.0, 1);
    assert_eq!(InlineStyle::ITALIC.0, 2);
    assert_eq!(InlineStyle::UNDERLINE.0, 4);
    assert_eq!(InlineStyle::ALL.0, 7);
    assert_eq!(InlineStyle::HEADING.0, 8);
    assert_eq!(InlineStyle::ACCENT.0, 16);
    assert_eq!(InlineStyle::MUTED.0, 32);
    assert_eq!(InlineStyle::CODE.0, 64);
    assert_eq!(InlineStyle::CODE_BLOCK.0, 128);
    assert_eq!(InlineStyle::DIFF_ADD.0, 256);
    assert_eq!(InlineStyle::DIFF_DEL.0, 512);
    assert_eq!(InlineStyle::STRIKE.0, 1024);
    assert_eq!(InlineStyle::ALL_DISPLAY.0, 2047);

    // 4 new bits occupy bits 11..=14 (bit 15 still free)
    assert_eq!(InlineStyle::MATH.0, 2048);
    assert_eq!(InlineStyle::SUP.0, 4096);
    assert_eq!(InlineStyle::SUB.0, 8192);
    assert_eq!(InlineStyle::LINK.0, 16384);
    assert_eq!(InlineStyle::ALL_EXTENDED.0, 32767);

    let combined = InlineStyle::MATH
        .union(InlineStyle::SUP)
        .union(InlineStyle::SUB)
        .union(InlineStyle::LINK);
    assert_eq!(InlineStyle::ALL_DISPLAY.intersection(combined), InlineStyle::NONE);
    assert_eq!(combined.to_names(), vec!["math", "sup", "sub", "link"]);
    assert_eq!(
        InlineStyle::from_names(["math", "sup", "sub", "link"]),
        combined
    );

    let rt = RichText::new(
        "E=mc2 ai 文档",
        vec![
            StyleSpan::new(0, 5, InlineStyle::MATH),
            StyleSpan::new(4, 5, InlineStyle::SUP),
            StyleSpan::new(6, 8, InlineStyle::MATH),
            StyleSpan::new(7, 8, InlineStyle::SUB),
            StyleSpan::new(9, 11, InlineStyle::LINK),
        ],
    );
    let json = rt.spans_to_json();
    assert!(json.contains("\"math\""));
    assert!(json.contains("\"sup\""));
    assert!(json.contains("\"sub\""));
    assert!(json.contains("\"link\""));

    let restored = RichText::from_db(rt.text.clone(), &json, 10_000).expect("from_db roundtrip");
    assert_eq!(restored, rt);

    // slice_chars and join preserve new bits
    let sliced = rt.slice_chars(0, 5);
    assert_eq!(sliced.text, "E=mc2");
    assert!(find_span(&sliced, "2", InlineStyle::MATH.union(InlineStyle::SUP)).is_some());

    let joined = RichText::join(&[sliced, rt.slice_chars(8, 11)]);
    assert_eq!(joined.text, "E=mc2 文档");
    assert!(find_span(&joined, "文档", InlineStyle::LINK).is_some());
}

// ---------------------------------------------------------------------------
// 2. LaTeX Math Protection & Currency / Streaming Safety
// ---------------------------------------------------------------------------

#[test]
fn latex_math_protects_asterisks_and_underscores_from_emphasis_corruption() {
    // Critical bugfix case 1: `$f^*(x) * g^*(x)$` must NEVER strip `*` or italicize
    let s1 = "卷积定义：$f^*(x) * g^*(x)$ 为共轭乘积。";
    assert!(has_markdown_syntax(s1));
    assert!(has_complex_formula_or_table(s1));
    let rt1 = render_translation_markdown(s1, false);
    assert_eq!(rt1.text, "卷积定义：f*(x) * g*(x) 为共轭乘积。");
    assert!(
        !rt1.spans.iter().any(|s| s.styles.contains(InlineStyle::ITALIC)),
        "asterisks inside $f^*(x) * g^*(x)$ must NEVER become italic: {:?}",
        rt1.spans
    );
    let sup_stars: Vec<_> = rt1
        .spans
        .iter()
        .filter(|s| {
            span_text(&rt1, s) == "*"
                && s.styles.contains(InlineStyle::MATH)
                && s.styles.contains(InlineStyle::SUP)
        })
        .collect();
    assert_eq!(sup_stars.len(), 2, "both ^* markers must be MATH | SUP");

    // Critical bugfix case 2: `$a_i + b_j$` must NEVER italicize `_i + b_`
    let s2 = "向量求和 $a_i + b_j = c_k$。";
    let rt2 = render_translation_markdown(s2, false);
    assert_eq!(rt2.text, "向量求和 ai + bj = ck。");
    assert!(!rt2.spans.iter().any(|s| s.styles.contains(InlineStyle::ITALIC)));
    assert!(find_span(&rt2, "i", InlineStyle::MATH.union(InlineStyle::SUB)).is_some());
    assert!(find_span(&rt2, "j", InlineStyle::MATH.union(InlineStyle::SUB)).is_some());
    assert!(find_span(&rt2, "k", InlineStyle::MATH.union(InlineStyle::SUB)).is_some());

    // Critical bugfix case 3: `\begin{equation*}...\end{equation*}`
    let s3 = "方程如下：\n\\begin{equation*}\nf^*(x) * g^*(x) = a_i + b_j\n\\end{equation*}";
    assert!(has_markdown_syntax(s3));
    assert!(has_complex_formula_or_table(s3));
    let rt3 = render_translation_markdown(s3, false);
    assert!(!rt3.text.contains("\\begin{equation*}"));
    assert!(!rt3.text.contains("\\end{equation*}"));
    assert!(rt3.text.contains("  f*(x) * g*(x) = ai + bj"));
    assert!(!rt3.spans.iter().any(|s| s.styles.contains(InlineStyle::ITALIC)));
    assert!(rt3.spans.iter().any(|s| s.styles.contains(InlineStyle::MATH)));

    // Nested math inside bold/italic prose: outer bold must not be prematurely closed by math `*`
    let s4 = "**重点公式 $f^*(x) * g^*(x)$ 与 $a_i$ 详解**";
    let rt4 = render_translation_markdown(s4, false);
    assert_eq!(rt4.text, "重点公式 f*(x) * g*(x) 与 ai 详解");
    assert!(rt4
        .spans
        .iter()
        .all(|s| s.styles.contains(InlineStyle::BOLD)));
    assert!(rt4
        .spans
        .iter()
        .any(|s| s.styles.contains(InlineStyle::BOLD.union(InlineStyle::MATH))));
}

#[test]
fn currency_amounts_never_trigger_math_while_adjacent_formulas_do() {
    let currency_only = [
        "价格是 $100。",
        "预算范围从 $50 to $80 不等。",
        "Costs $50-$80 or $10.50 + $20.50 per user.",
        "US$100 and US$200 are both accepted.",
        "Escaped \\$x\\$ stays literal.",
        "Plain price $1,250.00 only.",
    ];
    for text in currency_only {
        assert!(
            !has_markdown_syntax(text),
            "currency false positive in has_markdown_syntax: {text}"
        );
        assert!(
            !has_complex_formula_or_table(text),
            "currency false positive in has_complex_formula_or_table: {text}"
        );
        assert!(
            !has_rich_preview_content(text),
            "currency false positive in has_rich_preview_content: {text}"
        );
        let rt = render_translation_markdown(text, false);
        assert_eq!(rt.text, text);
        assert!(rt.spans.is_empty());
        let rt_s = render_translation_markdown(text, true);
        assert_eq!(rt_s.text, text);
        assert!(rt_s.spans.is_empty());
    }

    // Currency + real inline math in the same sentence
    let mixed = "价格从 $50 to $80，满足 $x_1 + x_2 = 130$（含 $50 ($y=1$) 说明）。";
    assert!(has_markdown_syntax(mixed));
    assert!(has_complex_formula_or_table(mixed));
    let rt = render_translation_markdown(mixed, false);
    assert!(rt.text.contains("$50 to $80"));
    assert!(rt.text.contains("x1 + x2 = 130"));
    assert!(rt.text.contains("$50 (y=1)"));
    assert!(find_span(&rt, "1", InlineStyle::MATH.union(InlineStyle::SUB)).is_some());
}

#[test]
fn streaming_unclosed_math_stays_intact_muted_and_never_eats_prose() {
    let cases = [
        ("公式正在生成：$\\alpha + a_i", "公式正在生成：", "$\\alpha + a_i"),
        ("推导如下：$$\\frac{a_1 * b_2}{c}", "推导如下：", "$$\\frac{a_1 * b_2}{c}"),
        ("矩阵：\\[a_i * b_j", "矩阵：", "\\[a_i * b_j"),
        ("内联：\\(f^*(x) * g", "内联：", "\\(f^*(x) * g"),
        ("即将输出：$", "即将输出：", "$"),
    ];
    for (input, prefix, tail) in cases {
        let rt = render_translation_markdown(input, true);
        assert!(
            rt.text.starts_with(prefix),
            "streaming unclosed math ate prefix for `{input}`: got `{}`",
            rt.text
        );
        assert!(
            rt.text.ends_with(tail),
            "streaming unclosed math corrupted tail for `{input}`: got `{}`",
            rt.text
        );
        assert!(
            !rt.spans.iter().any(|s| s.styles.contains(InlineStyle::ITALIC)),
            "unclosed math must never turn `*`/`_` italic for `{input}`"
        );
        assert!(
            find_span(&rt, tail, InlineStyle::MUTED).is_some(),
            "unclosed streaming math tail should be muted for `{input}`: {:?}",
            rt.spans
        );
    }

    // Multi-line unclosed $$ during streaming preserves prior prose and tail formula lines
    let multi = "结果如下：\n$$\nf^*(x) * g^*(x)";
    let rt_m = render_translation_markdown(multi, true);
    assert!(rt_m.text.starts_with("结果如下：\n"));
    assert!(rt_m.text.contains("f*(x) * g*(x)") || rt_m.text.contains("f^*(x) * g^*(x)"));
    assert!(!rt_m.spans.iter().any(|s| s.styles.contains(InlineStyle::ITALIC)));

    // Non-streaming unclosed `$$` must NOT eat following paragraph after blank line
    let malformed = "$$\nunclosed\n\n正常 **粗体** 段落";
    let rt_nf = render_translation_markdown(malformed, false);
    assert!(rt_nf.text.contains("正常 粗体 段落"));
    assert!(find_span(&rt_nf, "粗体", InlineStyle::BOLD).is_some());
}

// ---------------------------------------------------------------------------
// 3. Layer 1 Unicode Math Prettier
// ---------------------------------------------------------------------------

#[test]
fn unicode_math_prettier_converts_greek_ops_frac_sqrt_text_accents_and_scripts() {
    // Greek letters including variants
    let greek = render_translation_markdown(
        r"$\alpha + \beta + \gamma + \varepsilon + \varphi = \Omega - \Delta$",
        false,
    );
    assert_eq!(greek.text, "α + β + γ + ε + φ = Ω - Δ");
    assert!(greek.spans.iter().all(|s| s.styles == InlineStyle::MATH));

    // Operators, relations, arrows, sets, logic, calculus, geometry, misc
    let ops = render_translation_markdown(
        r"$\forall x \in \mathbb{R}, x \le y \ge z \ne 0 \approx \infty \to \leftarrow \leftrightarrow \Rightarrow \Leftrightarrow \mapsto \emptyset \subset \subseteq \cup \cap \exists \neg \land \lor \partial \nabla \sum \prod \int \oint \perp \parallel \angle 90\degree \dots$",
        false,
    );
    for sym in [
        "∀", "∈", "ℝ", "≤", "≥", "≠", "≈", "∞", "→", "←", "↔", "⇒", "⇔", "↦", "∅", "⊂", "⊆",
        "∪", "∩", "∃", "¬", "∧", "∨", "∂", "∇", "∑", "∏", "∫", "∮", "⊥", "∥", "∠", "°", "…",
    ] {
        assert!(
            ops.text.contains(sym),
            "missing prettified symbol `{sym}` in `{}`",
            ops.text
        );
    }

    // More binary operators & relations
    let ops2 = render_translation_markdown(
        r"$a \equiv b \sim c \propto d \times e \cdot f \pm g \mp h \div k \notin S$",
        false,
    );
    for sym in ["≡", "∼", "∝", "×", "·", "±", "∓", "÷", "∉"] {
        assert!(ops2.text.contains(sym), "missing `{sym}` in `{}`", ops2.text);
    }

    // `\sqrt`, `\frac`, `\text`, `\mathrm`, `\mathbf`, `\hat`, `^{...}`, `_{...}`
    let expr = render_translation_markdown(
        r"$\text{Loss} = \frac{1}{N} \sum_{i=1}^{N} (y_i - \hat{y}_i)^2 + \frac{a + b}{c - d} + \sqrt{x} + \sqrt{x^2 + y^2} + \mathbf{w}^\top \mathrm{x}$",
        false,
    );
    assert!(expr.text.contains("Loss = 1/N ∑i=1N (yi - y\u{0302}i)2"));
    assert!(expr.text.contains("(a + b)/(c - d)"));
    assert!(expr.text.contains("√x + √(x2 + y2)"));
    assert!(expr.text.contains("w⊤ x"));
    assert!(find_span(&expr, "i=1", InlineStyle::MATH.union(InlineStyle::SUB)).is_some());
    assert!(find_span(&expr, "N", InlineStyle::MATH.union(InlineStyle::SUP)).is_some());
    assert!(find_span(&expr, "w", InlineStyle::MATH.union(InlineStyle::BOLD)).is_some());
    assert!(find_span(&expr, "⊤", InlineStyle::MATH.union(InlineStyle::SUP)).is_some());

    // Inline `\(...\)` strips delimiters
    let paren_math = render_translation_markdown(r"当 \(\lambda \to 0\) 时收敛。", false);
    assert_eq!(paren_math.text, "当 λ → 0 时收敛。");
    assert!(find_span(&paren_math, "λ → 0", InlineStyle::MATH).is_some());

    // Display `$$...$$` and `\[...\]` framed cleanly on their own block lines with subtle indent
    let display = render_translation_markdown(
        "质能方程：\n$$E = mc^2$$\n以及：\n\\[\n\\int_0^\\infty e^{-x} dx = 1\n\\]",
        false,
    );
    assert!(!display.text.contains("$$"));
    assert!(!display.text.contains("\\["));
    assert!(!display.text.contains("\\]"));
    assert!(display.text.contains("质能方程：\n  E = mc2\n以及：\n  ∫0∞ e-x dx = 1"));
    assert!(find_span(&display, "2", InlineStyle::MATH.union(InlineStyle::SUP)).is_some());
    assert!(find_span(&display, "0", InlineStyle::MATH.union(InlineStyle::SUB)).is_some());
    assert!(find_span(&display, "∞", InlineStyle::MATH.union(InlineStyle::SUP)).is_some());
    assert!(find_span(&display, "-x", InlineStyle::MATH.union(InlineStyle::SUP)).is_some());

    // Adversarial deep nesting must never stack-overflow
    let deep = format!("${}x{}$", "{".repeat(80), "}".repeat(80));
    let rt_deep = render_translation_markdown(&deep, false);
    assert!(rt_deep.text.contains('x'));
}

// ---------------------------------------------------------------------------
// 4. Extended Markdown Polish (H1-H6, Links/Images, Emphasis, Lists, Tables)
// ---------------------------------------------------------------------------

#[test]
fn extended_markdown_supports_h1_to_h6_links_images_emphasis_tasks_and_word_boundaries() {
    let md = "\
# H1 标题
#### H4 四级标题
##### H5 五级标题
###### H6 六级标题

访问 [Rust 官网](https://www.rust-lang.org) 与 [维基](https://en.wikipedia.org/wiki/Rust_(programming_language))，图 ![架构图](https://example.com/arch.png)。
支持 __下划线粗体__、_下划线斜体_、***粗斜体***，但 snake_case_ident 与 __init__ 与 foo__bar__baz 保持原样。

+ 加号列表项
- [ ] 待办任务
- [x] 已完成任务
  - [X] 嵌套已完成";

    assert!(has_markdown_syntax(md));
    assert!(has_rich_preview_content(md));
    assert!(!has_complex_formula_or_table(md));

    let rt = render_translation_markdown(md, false);

    // H1, H4, H5, H6 all rendered cleanly as HEADING | BOLD without `#`
    for h in ["H1 标题", "H4 四级标题", "H5 五级标题", "H6 六级标题"] {
        assert!(
            find_span(&rt, h, InlineStyle::HEADING.union(InlineStyle::BOLD)).is_some(),
            "heading `{h}` missing HEADING | BOLD in `{}`",
            rt.text
        );
    }
    assert!(!rt.text.contains("####"));
    assert!(!rt.text.contains("######"));

    // Links rendered with InlineStyle::LINK (URL stripped); image gracefully rendered as `[alt]`
    assert!(find_span(&rt, "Rust 官网", InlineStyle::LINK).is_some());
    assert!(find_span(&rt, "维基", InlineStyle::LINK).is_some());
    assert!(!rt.text.contains("https://"));
    assert!(rt.text.contains("[架构图]"));

    // `__bold__`, `_italic_`, `***bold italic***`
    assert!(find_span(&rt, "下划线粗体", InlineStyle::BOLD).is_some());
    assert!(find_span(&rt, "下划线斜体", InlineStyle::ITALIC).is_some());
    assert!(
        find_span(&rt, "粗斜体", InlineStyle::BOLD.union(InlineStyle::ITALIC)).is_some()
    );

    // snake_case & dunder identifiers untouched!
    assert!(rt.text.contains("snake_case_ident"));
    assert!(rt.text.contains("__init__"));
    assert!(rt.text.contains("foo__bar__baz"));

    // `+ ` bullet and GFM task list markers `☐ ` / `☑ `
    assert!(rt.text.contains("• 加号列表项"));
    assert!(rt.text.contains("☐ 待办任务"));
    assert!(rt.text.contains("☑ 已完成任务"));
    assert!(rt.text.contains("  ☑ 嵌套已完成"));
}

#[test]
fn gfm_pipe_table_renders_aligned_monospaced_columns_with_cjk_and_inline_math() {
    let md = "\
性能对比：

| 算法 | 时间复杂度 | 空间 |
| :--- | :---: | ---: |
| **快速排序** | $O(n \\log n)$ | $|x|$ |
| 归并排序 | $O(n \\log n)$ | $O(n)$ |";

    assert!(has_markdown_syntax(md));
    assert!(has_complex_formula_or_table(md));
    assert!(has_rich_preview_content(md));

    let rt = render_translation_markdown(md, false);
    assert!(rt.text.contains("性能对比："));
    assert!(rt.text.contains("│"));
    assert!(rt.text.contains("─┼─"));
    assert!(rt.text.contains("快速排序"));
    assert!(rt.text.contains("O(n log n)"));
    assert!(rt.text.contains("|x|"));
    assert!(!rt.text.contains("**快速排序**"));
    assert!(!rt.text.contains("$O(n"));

    // Every table line is styled with CODE_BLOCK
    let table_lines: Vec<&str> = rt
        .text
        .lines()
        .filter(|l| l.contains('│') || l.contains('┼'))
        .collect();
    assert_eq!(table_lines.len(), 4, "header + sep + 2 body rows expected");
    // Verify header has CODE_BLOCK | BOLD and separator has CODE_BLOCK | MUTED
    assert!(rt.spans.iter().any(|s| {
        s.styles
            .contains(InlineStyle::CODE_BLOCK.union(InlineStyle::BOLD))
    }));
    assert!(rt.spans.iter().any(|s| {
        s.styles
            .contains(InlineStyle::CODE_BLOCK.union(InlineStyle::MUTED))
    }));
}

// ---------------------------------------------------------------------------
// 5. Exported Detection Helper Contracts
// ---------------------------------------------------------------------------

#[test]
fn detection_helpers_distinguish_plain_simple_rich_and_complex_content() {
    // Plain prose & code-like identifiers -> false across all 3
    for plain in [
        "普通中文译文，没有任何格式。",
        "2 * 3 * 4 = 24, snake_case_ident, __init__, $100, $50 to $80",
    ] {
        assert!(!has_markdown_syntax(plain));
        assert!(!has_rich_preview_content(plain));
        assert!(!has_complex_formula_or_table(plain));
    }

    // Trivial single inline bold -> markdown true, rich preview & complex false
    let simple = "这里有一个 **重点**。";
    assert!(has_markdown_syntax(simple));
    assert!(!has_rich_preview_content(simple));
    assert!(!has_complex_formula_or_table(simple));

    // Heading / fenced code / multi-feature Markdown -> rich preview true, complex false
    let rich_cases = [
        "#### 四级标题\n内容",
        "```bash\necho $HOME $PATH\n```",
        "> **提示**：请查看 [文档](https://example.com)",
        "- 第一项\n- 第二项",
    ];
    for text in rich_cases {
        assert!(has_markdown_syntax(text), "expected markdown for: {text}");
        assert!(
            has_rich_preview_content(text),
            "expected rich preview for: {text}"
        );
        assert!(
            !has_complex_formula_or_table(text),
            "did NOT expect complex formula/table for: {text}"
        );
    }

    // Inline code containing `$x$` or `<table>` must NOT trigger complex formula/table
    let code_escaped = "请勿解析 `$x^2$` 或 `<table>` 字面量。";
    assert!(!has_complex_formula_or_table(code_escaped));

    // Complex formulas and GFM/HTML tables -> both complex and rich preview true
    let complex_cases = [
        "能量公式 $E = mc^2$",
        "$$\n\\frac{a}{b}\n$$",
        "\\[x^2 + y^2 = r^2\\]",
        "内联 \\(\\alpha + \\beta\\)",
        "\\begin{equation*} a_i = b_i \\end{equation*}",
        "| A | B |\n|---|---|\n| 1 | 2 |",
        "<table><tr><td>1</td><td>2</td></tr></table>",
    ];
    for text in complex_cases {
        assert!(
            has_complex_formula_or_table(text),
            "expected complex formula/table for: {text}"
        );
        assert!(
            has_rich_preview_content(text),
            "expected rich preview for: {text}"
        );
    }
}

// ---------------------------------------------------------------------------
// 6. Live Win32 RichEditBox Rendering for MATH, SUP, SUB, LINK
// ---------------------------------------------------------------------------

#[test]
fn live_win32_richedit_styles_math_sup_sub_link_across_themes_and_streaming() {
    let _ui_guard = crate::lock_win32_ui();
    use windows::core::w;
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Controls::RichEdit::{
        CFE_UNDERLINE, CHARFORMAT2W, CHARRANGE, EM_EXSETSEL, EM_GETCHARFORMAT, SCF_SELECTION,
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
            460,
            280,
            HWND::default(),
            None,
            hinst,
            None,
        )
        .expect("create hidden Win32 host")
    };

    let mut bx = RichEditBox::create_with_scrollbar(
        parent,
        1301,
        true,
        DARK_PALETTE.card_result,
        DARK_PALETTE.ink,
        "Microsoft YaHei UI",
        12,
        4,
        false,
    )
    .expect("create RichEditBox");
    bx.set_semantic_colors(DARK_PALETTE.accent_text, DARK_PALETTE.muted, 0x7DD3FC);
    bx.update_appearance(
        DARK_PALETTE.card_result,
        DARK_PALETTE.ink,
        "Microsoft YaHei UI",
        12,
        4,
    );

    // Render directly through our Markdown + Math pipeline!
    // Text: "x2 + ai Docs"
    //  0: 'x' (MATH)
    //  1: '2' (MATH | SUP)
    //  5: 'a' (MATH)
    //  6: 'i' (MATH | SUB)
    //  8..12: "Docs" (LINK)
    let rt = render_translation_markdown("$x^2$ + $a_i$ [Docs](https://example.com)", false);
    assert_eq!(rt.text, "x2 + ai Docs");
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

    // --- Verify Dark Theme Formatting (12pt = 240 twips) ---
    let math_dark = query_cf(bx.hwnd, 0);
    assert_eq!(face_name(&math_dark), "Cambria Math");
    assert_eq!(math_dark.Base.crTextColor.0, rgb_to_colorref(0xDCEBFF));
    assert_eq!(math_dark.Base.yOffset, 0);

    let sup_dark = query_cf(bx.hwnd, 1);
    assert_eq!(face_name(&sup_dark), "Cambria Math");
    assert!(
        sup_dark.Base.yOffset > 60 && sup_dark.Base.yOffset <= 100,
        "SUP yOffset should be ~+35% of 240 twips (+84), got {}",
        sup_dark.Base.yOffset
    );
    assert!(
        sup_dark.Base.yHeight >= 150 && sup_dark.Base.yHeight <= 190,
        "SUP yHeight should be ~72% of 240 twips (173), got {}",
        sup_dark.Base.yHeight
    );

    let sub_dark = query_cf(bx.hwnd, 6);
    assert_eq!(face_name(&sub_dark), "Cambria Math");
    assert!(
        sub_dark.Base.yOffset < -30 && sub_dark.Base.yOffset >= -70,
        "SUB yOffset should be ~-20% of 240 twips (-48), got {}",
        sub_dark.Base.yOffset
    );
    assert!(
        sub_dark.Base.yHeight >= 150 && sub_dark.Base.yHeight <= 190,
        "SUB yHeight should be ~72% of 240 twips (173), got {}",
        sub_dark.Base.yHeight
    );

    let link_dark = query_cf(bx.hwnd, 9);
    assert_ne!(
        link_dark.Base.dwEffects.0 & CFE_UNDERLINE.0,
        0,
        "LINK must set CFE_UNDERLINE"
    );
    assert_eq!(
        link_dark.Base.crTextColor.0,
        rgb_to_colorref(DARK_PALETTE.accent_text),
        "LINK must use Dark accent_text color"
    );

    // --- Switch to Light Theme + 14pt (280 twips) ---
    bx.set_semantic_colors(LIGHT_PALETTE.accent_text, LIGHT_PALETTE.muted, 0x0369A1);
    bx.update_appearance(
        LIGHT_PALETTE.card_result,
        LIGHT_PALETTE.ink,
        "Microsoft YaHei UI",
        14,
        8,
    );

    let math_light = query_cf(bx.hwnd, 0);
    assert_eq!(face_name(&math_light), "Cambria Math");
    assert_eq!(math_light.Base.crTextColor.0, rgb_to_colorref(0x1E3A5F));

    let sup_light = query_cf(bx.hwnd, 1);
    assert!(
        sup_light.Base.yOffset > sup_dark.Base.yOffset,
        "SUP yOffset must scale up from 12pt ({}) to 14pt ({})",
        sup_dark.Base.yOffset,
        sup_light.Base.yOffset
    );
    assert!(
        sup_light.Base.yHeight > sup_dark.Base.yHeight,
        "SUP yHeight must scale up with 14pt font"
    );

    let sub_light = query_cf(bx.hwnd, 6);
    assert!(
        sub_light.Base.yOffset < sub_dark.Base.yOffset,
        "SUB yOffset must scale down from 12pt ({}) to 14pt ({})",
        sub_dark.Base.yOffset,
        sub_light.Base.yOffset
    );

    let link_light = query_cf(bx.hwnd, 9);
    assert_ne!(link_light.Base.dwEffects.0 & CFE_UNDERLINE.0, 0);
    assert_eq!(
        link_light.Base.crTextColor.0,
        rgb_to_colorref(LIGHT_PALETTE.accent_text)
    );

    // --- StreamRevealer + set_rich_text_animated preserves MATH/SUP/SUB/LINK cleanly ---
    let mut rev = StreamRevealer::new();
    rev.push_partial(&rt);
    while let Some(frame) = rev.advance(0.016) {
        bx.set_rich_text_animated(&frame, 0.0, false);
    }
    rev.finish(&rt);
    bx.set_rich_text_animated(&rt, 0.0, false);
    bx.finish_fade_immediately();
    assert_eq!(bx.get_text(), rt.text);
    let sup_after_stream = query_cf(bx.hwnd, 1);
    assert!(sup_after_stream.Base.yOffset > 0);
    let link_after_stream = query_cf(bx.hwnd, 9);
    assert_ne!(link_after_stream.Base.dwEffects.0 & CFE_UNDERLINE.0, 0);

    // --- set_plain must cleanly reset yOffset to 0 and clear CFE_UNDERLINE ---
    bx.set_plain("Plain text after math and links");
    let plain_cf = query_cf(bx.hwnd, 1);
    assert_eq!(plain_cf.Base.yOffset, 0, "set_plain must reset yOffset to 0");
    assert_eq!(
        plain_cf.Base.dwEffects.0 & CFE_UNDERLINE.0,
        0,
        "set_plain must clear CFE_UNDERLINE"
    );

    unsafe {
        let _ = DestroyWindow(parent);
    }
}
