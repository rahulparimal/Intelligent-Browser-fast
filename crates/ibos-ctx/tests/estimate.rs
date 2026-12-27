//! The token estimate is fitted to the pages the agent shows. These are the largest page of each harness task in both views,
//! with the exact `o200k_base` count recorded when the benchmark ran.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use ibos_ctx::{FittedTokenizer, Tokenizer};

#[test]
fn the_estimate_is_within_ten_percent_on_every_harness_page() {
    let data = include_str!("fixtures/harness_pages.jsonl");
    let mut checked = 0;
    for line in data.lines() {
        let v: serde_json::Value = serde_json::from_str(line).unwrap();
        let (page, exact) = (v["page"].as_str().unwrap(), v["tokens"].as_u64().unwrap() as f64);
        let est = FittedTokenizer.count(page) as f64;
        let err = (est - exact).abs() / exact;
        assert!(
            err <= 0.10,
            "{} ({}): estimate {est} vs exact {exact} ({:.1}% off)",
            v["task"],
            v["view"],
            err * 100.0
        );
        checked += 1;
    }
    assert_eq!(checked, 20);
}

#[test]
fn the_estimate_counts_nothing_for_nothing_and_something_for_anything() {
    assert_eq!(FittedTokenizer.count(""), 0);
    assert!(FittedTokenizer.count("a") >= 1);
    assert!(FittedTokenizer.count("日本語") >= 1);
}
