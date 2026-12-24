//! Integration tests for `bluefeather_translator::core::preview_html`:
//! - Offline embedded KaTeX 0.16.x asset catalog (gzip headers, 20 WOFF2 fonts, traversal guard)
//! - Pure-Rust Markdown + LaTeX rendering (GFM tables, code blocks, task lists, complex math)
//! - Currency safety (`$100`, `$50–$80`), streaming unclosed math, and block-key stability
//! - Strict XSS sanitization and PaddleOCR-VL HTML `<table>` allowlist sanitizer.

use bluefeather_translator::core::preview_html::{
    build_render_message_json, build_theme_message_json_compact, lookup_preview_asset,
    render_markdown_blocks,
};

const ALL_KATEX_FONTS: &[&str] = &[
    "/fonts/KaTeX_AMS-Regular.woff2",
    "/fonts/KaTeX_Caligraphic-Bold.woff2",
    "/fonts/KaTeX_Caligraphic-Regular.woff2",
    "/fonts/KaTeX_Fraktur-Bold.woff2",
    "/fonts/KaTeX_Fraktur-Regular.woff2",
    "/fonts/KaTeX_Main-Bold.woff2",
    "/fonts/KaTeX_Main-BoldItalic.woff2",
    "/fonts/KaTeX_Main-Italic.woff2",
    "/fonts/KaTeX_Main-Regular.woff2",
    "/fonts/KaTeX_Math-BoldItalic.woff2",
    "/fonts/KaTeX_Math-Italic.woff2",
    "/fonts/KaTeX_SansSerif-Bold.woff2",
    "/fonts/KaTeX_SansSerif-Italic.woff2",
    "/fonts/KaTeX_SansSerif-Regular.woff2",
    "/fonts/KaTeX_Script-Regular.woff2",
    "/fonts/KaTeX_Size1-Regular.woff2",
    "/fonts/KaTeX_Size2-Regular.woff2",
    "/fonts/KaTeX_Size3-Regular.woff2",
    "/fonts/KaTeX_Size4-Regular.woff2",
    "/fonts/KaTeX_Typewriter-Regular.woff2",
];

#[test]
fn embedded_assets_resolve_with_valid_gzip_and_woff2_headers_and_compact_budget() {
    let index = lookup_preview_asset("/").expect("root must resolve to index.html");
    let index_explicit = lookup_preview_asset("/index.html").expect("index.html must resolve");
    let index_origin =
        lookup_preview_asset("https://bluefeather.local/?v=1#top").expect("origin root resolves");
    assert_eq!(index, index_explicit);
    assert_eq!(index, index_origin);
    assert_eq!(index.content_type, "text/html; charset=utf-8");
    assert_eq!(index.content_encoding, None);

    let index_str = std::str::from_utf8(index.bytes).expect("index.html must be UTF-8");
    assert!(!index_str.contains("http://"), "no external http links");
    assert!(!index_str.contains("https://"), "no CDN https links");
    assert!(
        !index_str.contains("<script>"),
        "index.html must have zero inline <script>"
    );
    for required_ref in [
        "/katex.min.css",
        "/preview.css",
        "/katex.min.js",
        "/copy-tex.min.js",
        "/preview.js",
    ] {
        assert!(
            index_str.contains(required_ref),
            "index.html missing asset reference: {required_ref}"
        );
    }

    let css = lookup_preview_asset("/preview.css").expect("preview.css resolves");
    assert_eq!(css.content_type, "text/css; charset=utf-8");
    assert_eq!(css.content_encoding, None);

    let js = lookup_preview_asset("/preview.js").expect("preview.js resolves");
    assert_eq!(js.content_type, "application/javascript; charset=utf-8");
    assert_eq!(js.content_encoding, None);

    let mut total_bytes = index.bytes.len() + css.bytes.len() + js.bytes.len();

    for (path, expected_ct) in [
        ("/katex.min.css", "text/css; charset=utf-8"),
        ("/katex.min.js", "application/javascript; charset=utf-8"),
        ("/copy-tex.min.js", "application/javascript; charset=utf-8"),
    ] {
        let asset = lookup_preview_asset(path).unwrap_or_else(|| panic!("missing asset {path}"));
        assert_eq!(asset.content_type, expected_ct);
        assert_eq!(
            asset.content_encoding, None,
            "{path} must be served uncompressed for WebView2 CreateWebResourceResponse compatibility"
        );
        let text = std::str::from_utf8(asset.bytes)
            .unwrap_or_else(|e| panic!("{path} must be valid UTF-8: {e}"));
        assert!(!text.is_empty(), "{path} must be non-empty");
        if path == "/katex.min.css" {
            assert!(text.contains("@font-face") && text.contains(".woff2"));
            assert!(!text.contains(".ttf"), "katex.min.css should strip .ttf fallbacks");
        } else if path == "/katex.min.js" {
            assert!(text.contains("katex"), "katex.min.js must define katex");
        }
        // Also verify full virtual origin lookup with query string
        let with_origin = lookup_preview_asset(&format!("https://bluefeather.local{path}?cb=1"))
            .expect("origin + query lookup must succeed");
        assert_eq!(asset.bytes.len(), with_origin.bytes.len());
        total_bytes += asset.bytes.len();
    }

    assert_eq!(ALL_KATEX_FONTS.len(), 20);
    for &font_path in ALL_KATEX_FONTS {
        let font = lookup_preview_asset(font_path)
            .unwrap_or_else(|| panic!("missing KaTeX font {font_path}"));
        assert_eq!(font.content_type, "font/woff2");
        assert_eq!(font.content_encoding, None);
        assert!(
            font.bytes.starts_with(b"wOF2"),
            "{font_path} must start with WOFF2 magic header"
        );
        total_bytes += font.bytes.len();
    }

    assert!(
        total_bytes < 640 * 1024,
        "embedded preview bundle must stay lean (<640 KB), got {total_bytes} bytes"
    );
}

#[test]
fn asset_lookup_rejects_traversal_and_foreign_origins() {
    for bad in [
        "",
        "/../Cargo.toml",
        "/fonts/../index.html",
        "/fonts/%2e%2e/index.html",
        "/fonts/%2E%2E/index.html",
        "/fonts/%2findex.html",
        "/fonts\\KaTeX_Main-Regular.woff2",
        "/fonts/%5cKaTeX_Main-Regular.woff2",
        "https://bluefeather.local.evil.com/index.html",
        "http://bluefeather.local/index.html",
        "https://cdn.jsdelivr.net/npm/katex/dist/katex.min.js",
        "//bluefeather.local/index.html",
        "/index.html\0.png",
        "/does-not-exist.js",
    ] {
        assert!(
            lookup_preview_asset(bad).is_none(),
            "unsafe or unknown path must be rejected: {bad:?}"
        );
    }
}

#[test]
fn gfm_tables_code_blocks_and_task_lists_render_cleanly() {
    let md = "\
# 标题一

| 模型 | 速度 | 精度 |
| :--- | :---: | ---: |
| Model A | $O(n \\log n)$ | 95.2% |
| Model B | $|x| + 1$ | 97.8% |

- [x] 已完成任务
- [ ] 待办任务

```rust
fn main() {
    let price = \"$100 + $x$\";
    let html = \"<script>alert(1)</script>\";
}
```";

    let blocks = render_markdown_blocks(md, false);
    assert_eq!(blocks.len(), 4, "expected heading, table, task list, code block");

    assert_eq!(blocks[0].html, "<h1>标题一</h1>");

    // GFM table wrapped in .bf-table-wrap with alignments & math preserved without breaking pipes
    let tbl = &blocks[1].html;
    assert!(tbl.starts_with(r#"<div class="bf-table-wrap"><table>"#));
    assert!(tbl.contains(r#"<th class="bf-align-left">模型</th>"#));
    assert!(tbl.contains(r#"<th class="bf-align-center">速度</th>"#));
    assert!(tbl.contains(r#"<th class="bf-align-right">精度</th>"#));
    assert!(tbl.contains(r#"data-tex="O(n \log n)""#));
    assert!(
        tbl.contains(r#"data-tex="|x| + 1""#),
        "pipe inside inline math must not break GFM table columns: {tbl}"
    );

    // Task list checkboxes
    let list = &blocks[2].html;
    assert!(list.contains(r#"<li class="bf-task-item"><input type="checkbox" disabled checked>"#));
    assert!(list.contains(r#"<li class="bf-task-item"><input type="checkbox" disabled>"#));

    // Fenced code block header + copy button + literal untouched `$x$` and escaped `<script>`
    let code = &blocks[3].html;
    assert!(code.starts_with(
        r#"<div class="bf-code-wrap"><div class="bf-code-head"><span>rust</span><button class="bf-copy-code" type="button">复制</button></div><pre><code>"#
    ));
    assert!(code.contains("$100 + $x$"));
    assert!(!code.contains("bf-math"), "math must not be extracted inside fenced code");
    assert!(!code.contains("<script>"), "HTML inside code must be escaped");
    assert!(code.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
}

#[test]
fn paddle_ocr_html_table_preserved_and_strictly_sanitized() {
    let dirty_table = r#"<table class="evil" onclick="alert(1)" style="width:9999px">
<thead><tr><th colspan="2" style="color:red" onmouseover="x()">指标<sup>1</sup></th></tr></thead>
<tbody>
<tr><td rowspan="2" onclick="steal()">分组<sub>a</sub><br>换行</td><td colspan="bad"><script>alert('xss')</script>值 $x^2 + 1$</td></tr>
<tr><td><iframe src="https://evil.example">boom</iframe><style>body{display:none}</style><img src=x onerror=alert(1)>安全文本</td></tr>
</tbody>
</table>"#;

    let blocks = render_markdown_blocks(dirty_table, false);
    assert_eq!(blocks.len(), 1);
    let html = &blocks[0].html;

    assert!(html.starts_with(r#"<div class="bf-table-wrap"><table>"#));
    assert!(html.contains(r#"<th colspan="2">指标<sup>1</sup></th>"#));
    assert!(html.contains(r#"<td rowspan="2">分组<sub>a</sub><br>换行</td>"#));
    assert!(html.contains(r#"data-tex="x^2 + 1""#));
    assert!(html.contains("安全文本"));

    // All dangerous tags, payloads, and attributes must be stripped
    for forbidden in [
        "<script",
        "alert(",
        "<iframe",
        "boom",
        "<style",
        "display:none",
        "<img",
        "onclick",
        "onmouseover",
        "onerror",
        "style=",
        "class=\"evil\"",
        "colspan=\"bad\"",
    ] {
        assert!(
            !html.contains(forbidden),
            "forbidden fragment `{forbidden}` leaked into sanitized table: {html}"
        );
    }

    // Streaming unclosed HTML table must auto-close cleanly
    let partial = "<table><tr><td>A</td><td>B";
    let partial_blocks = render_markdown_blocks(partial, true);
    assert_eq!(partial_blocks.len(), 1);
    assert!(partial_blocks[0].html.ends_with("</td></tr></table></div>"));
}

#[test]
fn xss_raw_html_and_unsafe_links_are_blocked() {
    let md = "\
<script>alert('xss')</script>

Hello <img src=x onerror=alert(1)> and <iframe src=\"https://evil.com\"></iframe> world.

[evil js](javascript:alert(1))
[evil upper](JAVASCRIPT:alert(2))
[evil data](data:text/html,<script>alert(3)</script>)
[evil file](file:///C:/Windows/win.ini)
[evil vbs](vbscript:msgbox(1))
[safe https](https://example.com/path?a=1&b=2)
[safe mail](mailto:user@example.com)";

    let blocks = render_markdown_blocks(md, false);
    let combined: String = blocks.iter().map(|b| b.html.as_str()).collect();

    assert!(!combined.contains("<script"));
    assert!(!combined.contains("<img"));
    assert!(!combined.contains("<iframe"));
    assert!(!combined.contains("javascript:"));
    assert!(!combined.contains("JAVASCRIPT:"));
    assert!(!combined.contains("data:text/html"));
    assert!(!combined.contains("file:///"));
    assert!(!combined.contains("vbscript:"));

    // Raw HTML escaped as visible text; unsafe link labels preserved without <a>
    assert!(combined.contains("&lt;script&gt;alert('xss')&lt;/script&gt;"));
    assert!(combined.contains("evil js"));
    assert!(combined.contains("evil file"));

    // Safe links emit rel="noopener noreferrer" with properly escaped href
    assert!(combined.contains(
        r#"<a href="https://example.com/path?a=1&amp;b=2" rel="noopener noreferrer">safe https</a>"#
    ));
    assert!(combined.contains(
        r#"<a href="mailto:user@example.com" rel="noopener noreferrer">safe mail</a>"#
    ));
}

#[test]
fn currency_amounts_stay_literal_prose_in_both_final_and_streaming_modes() {
    let cases = [
        "The ticket costs $100 today.",
        "Budget range is $50–$80 per seat.",
        "Price moved from $50 to $80 overnight.",
        "Compare $12.50 and $1,000.00 carefully.",
        "Cost is $50-$80 or $90/$100.",
        "Plan costs $50/mo or $500/yr.",
    ];

    for text in cases {
        for streaming in [false, true] {
            let blocks = render_markdown_blocks(text, streaming);
            assert_eq!(blocks.len(), 1);
            assert!(
                !blocks[0].html.contains("bf-math"),
                "currency misclassified as math (streaming={streaming}) for `{text}`: {}",
                blocks[0].html
            );
            assert!(blocks[0].html.contains('$'));
        }
    }

    // Mixed currency + genuine math in the same paragraph
    let mixed = "A GPU costs $500 and runs in $O(n \\log n)$ time; inline code `$x$` stays code.";
    let blocks = render_markdown_blocks(mixed, false);
    assert_eq!(blocks.len(), 1);
    assert!(blocks[0].html.contains("$500"));
    assert!(blocks[0]
        .html
        .contains(r#"<span class="bf-math" data-display="0" data-tex="O(n \log n)">O(n \log n)</span>"#));
    assert!(blocks[0].html.contains("<code>$x$</code>"));
}

#[test]
fn complex_latex_preserves_asterisks_underscores_and_backslashes() {
    let md = r#"Inline star product $f^*(x) * g^*(x)$ with indices $a_i + b_j$ and \(\alpha_1 + \beta_2\).

$$
f(x) = \begin{cases}
\frac{x^2 + 1}{2} & x > 0 \\
-x & x \le 0
\end{cases}
$$

\[\sum_{i=1}^{n} x_i^2 = \frac{n(n+1)(2n+1)}{6}\]"#;

    let blocks = render_markdown_blocks(md, false);
    assert_eq!(blocks.len(), 3, "expected paragraph + two display math blocks");

    let p = &blocks[0].html;
    assert!(!p.contains("<em>"), "stars/underscores inside math must never trigger italic: {p}");
    assert!(p.contains(r#"<span class="bf-math" data-display="0" data-tex="f^*(x) * g^*(x)">f^*(x) * g^*(x)</span>"#));
    assert!(p.contains(r#"<span class="bf-math" data-display="0" data-tex="a_i + b_j">a_i + b_j</span>"#));
    assert!(p.contains(r#"<span class="bf-math" data-display="0" data-tex="\alpha_1 + \beta_2">\alpha_1 + \beta_2</span>"#));

    let d1 = &blocks[1].html;
    assert!(d1.starts_with(r#"<span class="bf-math" data-display="1" data-tex=""#));
    assert!(d1.contains(r"\begin{cases}"));
    assert!(d1.contains(r"\frac{x^2 + 1}{2} &amp; x &gt; 0 \\"));
    assert!(d1.contains(r"\end{cases}"));

    let d2 = &blocks[2].html;
    assert!(d2.contains(r#"data-display="1""#));
    assert!(d2.contains(r#"\sum_{i=1}^{n} x_i^2 = \frac{n(n+1)(2n+1)}{6}"#));
}

#[test]
fn streaming_unclosed_math_emits_pending_span_cleanly() {
    let cases = [
        ("公式推导：\n\n$$\\sum_{i=1}^{n", "1"),
        ("推导：\\[\\int_0^1 e^{-x}", "1"),
        ("设 \\(\\alpha_i + \\beta_", "0"),
        ("能量公式 $E = mc^", "0"),
    ];

    for (raw, expected_disp) in cases {
        let blocks = render_markdown_blocks(raw, true);
        let last = blocks.last().expect("must produce at least one block");
        let needle = format!(r#"<span class="bf-math-pending" data-display="{expected_disp}">"#);
        assert!(
            last.html.contains(&needle),
            "expected `{needle}` for streaming input `{raw}`, got `{}`",
            last.html
        );
    }

    // When streaming is false, unclosed math delimiters stay literal (no pending span)
    let non_stream = render_markdown_blocks("Draft $$\\sum_{i=1}^n", false);
    assert!(!non_stream[0].html.contains("bf-math-pending"));
}

#[test]
fn block_keys_stay_stable_when_appending_paragraphs_and_json_builders_are_valid() {
    let step1 = "# 标题\n\n第一段包含公式 $E = mc^2$。";
    let step2 = "# 标题\n\n第一段包含公式 $E = mc^2$。\n\n第二段正在流式生成 $$\\frac{a}{";
    let step3 = "# 标题\n\n第一段包含公式 $E = mc^2$。\n\n第二段正在流式生成 $$\\frac{a}{b}$$\n\n第三段新增。";

    let b1 = render_markdown_blocks(step1, true);
    let b2 = render_markdown_blocks(step2, true);
    let b3 = render_markdown_blocks(step3, false);

    assert_eq!(b1.len(), 2);
    assert_eq!(b2.len(), 3);
    assert_eq!(b3.len(), 4);

    // Completed prefix blocks MUST keep exact same key & HTML across streaming updates
    assert_eq!(b1[0], b2[0]);
    assert_eq!(b1[1], b2[1]);
    assert_eq!(b1[0], b3[0]);
    assert_eq!(b1[1], b3[1]);
    // Key must be 16-char lowercase hex FNV-1a
    assert_eq!(b1[0].key.len(), 16);
    assert!(b1[0].key.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
    // Trailing block key changes once formula closes
    assert_ne!(b2[2].key, b3[2].key);

    // Render JSON payload contract
    let render_json = build_render_message_json(step3, false);
    let rval: serde_json::Value =
        serde_json::from_str(&render_json).expect("render message must be valid JSON");
    assert_eq!(rval["type"].as_str(), Some("render"));
    assert_eq!(rval["streaming"].as_bool(), Some(false));
    assert_eq!(rval["blocks"].as_array().map(|a| a.len()), Some(4));

    // Theme JSON payload contract
    let theme_json = build_theme_message_json_compact(
        true,
        "#27272B",
        "#F5F5F7",
        "#98989D",
        "#0A84FF",
        "#1A2F4A",
        "#202023",
        "#38383C",
        "Microsoft YaHei UI",
        11.0,
        1.65,
        false,
    );
    let tval: serde_json::Value =
        serde_json::from_str(&theme_json).expect("theme message must be valid JSON");
    assert_eq!(tval["type"].as_str(), Some("theme"));
    assert_eq!(tval["dark"].as_bool(), Some(true));
    assert_eq!(tval["compact"].as_bool(), Some(false));
    let vars = tval["vars"].as_object().expect("vars must be JSON object");
    for required_var in [
        "--bg",
        "--ink",
        "--muted",
        "--accent",
        "--accent-soft",
        "--code-bg",
        "--border",
        "--table-stripe",
        "--quote-bar",
        "--font-family",
        "--font-size",
        "--line-height",
    ] {
        assert!(
            vars.contains_key(required_var),
            "theme vars missing required CSS custom property `{required_var}`"
        );
    }
    assert_eq!(vars["--bg"].as_str(), Some("#27272B"));
    assert_eq!(vars["--font-size"].as_str(), Some("11pt"));
    assert_eq!(vars["--line-height"].as_str(), Some("1.65"));
}
