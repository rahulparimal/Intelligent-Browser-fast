//! Regression tests for the second critic round (C72, C73): the token estimate on text unlike the benchmark pages, and an
//! append-only log whose first block was cut at the observation cap.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use ibos_ctx::history::StepRecord;
use ibos_ctx::{CacheTerms, ContextConfig, ContextEngine, Elem, FittedTokenizer, Snapshot, StepInputs, Tokenizer};

/// `(name, text, exact o200k_base count)`: the counts were taken with the exact tokenizer when the test was written.
fn samples() -> Vec<(&'static str, String, usize)> {
    vec![
        ("chinese", "这是一个很长的中文网页内容，价格是五十元。".repeat(100), 1500),
        ("chinese, no punctuation", "这是一个很长的中文网页内容没有空格".repeat(100), 1100),
        ("japanese", "ログインしてください注文の確認".repeat(100), 600),
        ("korean", "로그인하여 구매를 계속하십시오 ".repeat(100), 602),
        ("thai", "กรุณาเข้าสู่ระบบเพื่อดำเนินการต่อ".repeat(100), 1200),
        ("russian", "Пожалуйста войдите в систему чтобы продолжить покупку ".repeat(50), 601),
        ("arabic", "الرجاء تسجيل الدخول لمتابعة الشراء ".repeat(50), 452),
        ("hindi", "कृपया खरीदारी जारी रखने के लिए लॉग इन करें ".repeat(50), 652),
        ("greek", "Παρακαλώ συνδεθείτε για να συνεχίσετε ".repeat(50), 602),
        ("emoji", "😀🎉🚀👍".repeat(100), 600),
        ("german long words", "Datenschutzgrundverordnung Geschwindigkeitsbegrenzung ".repeat(50), 502),
        ("base64", "aGVsbG8gd29ybGQgdGhpcyBpcyBhIHNlY3JldAbcDefGhiJkl".repeat(20), 581),
        ("hex", "3f9a1c7be204d8a65f1e0b9c".repeat(40), 800),
        ("english", "Please sign in to continue with your purchase today. ".repeat(50), 501),
    ]
}

#[test]
fn the_estimate_never_falls_far_below_the_exact_count_on_any_script() {
    for (name, text, exact) in samples() {
        let est = FittedTokenizer.count(&text);
        assert!(
            est as f64 >= exact as f64 * 0.9,
            "{name}: estimate {est} is more than 10% below the exact count {exact}"
        );
        // and it is not absurdly high either: a page cap should not cut a page to a third of what fits
        assert!(est as f64 <= exact as f64 * 3.0, "{name}: estimate {est} against {exact}");
    }
}

#[test]
fn a_page_of_chinese_text_without_spaces_respects_the_observation_cap() {
    let line = "这是一个很长的中文网页内容没有空格".repeat(14);
    let snap = Snapshot {
        url: "u".into(),
        title: "t".into(),
        elems: (1..400u32).map(|i| (i, Elem::new("text", line.clone()))).collect(),
        more_below: 0,
    };
    let mut e = ContextEngine::new(
        ContextConfig { max_observation_tokens: 3000, ..ContextConfig::default() },
        Arc::new(FittedTokenizer),
    );
    let b = e.next(StepInputs { task: "t", snapshot: snap, note: None });
    // exact o200k costs Han text at most about 0.71 token per character
    let real_upper_bound = (b.prompt.tail.chars().count() as f64 * 0.71) as usize;
    assert!(real_upper_bound <= 3100, "the cap of 3000 tokens let {real_upper_bound} real tokens through");
}

#[test]
fn an_append_log_never_points_into_a_first_block_that_was_cut() {
    let mk = |c: &str| Snapshot {
        url: "u".into(),
        title: "t".into(),
        elems: (1..700u32)
            .map(|i| {
                (
                    i,
                    Elem::new(
                        "btn",
                        if i == 650 {
                            format!("Result line {c}")
                        } else {
                            format!("Button number {i} opens the page of item {}", i * 7)
                        },
                    ),
                )
            })
            .collect(),
        more_below: 0,
    };
    let mut e = ContextEngine::new(
        ContextConfig {
            compact_view: true,
            append_log: true,
            cache: CacheTerms { min_prefix: Some(512), read: 0.05, write: 1.25 },
            ..ContextConfig::default()
        },
        Arc::new(FittedTokenizer),
    );
    let a = e.next(StepInputs { task: "t", snapshot: mk("pending"), note: None });
    assert!(a.prompt.tail.contains("tokens omitted]"), "the page is larger than the cap");
    e.record_step(StepRecord { n: 1, action: "click 3".into(), outcome: "clicked".into() });
    let b = e.next(StepInputs { task: "t", snapshot: mk("done"), note: None });
    let last = b.prompt.blocks.last().unwrap();
    assert!(
        !last.contains('@') || b.prompt.blocks.len() == 1,
        "a later block refers to lines the model never saw: {}",
        last.chars().take(200).collect::<String>()
    );
}
