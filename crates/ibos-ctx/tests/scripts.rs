//! The estimate against `o200k_base` on text in many scripts and layouts (C98). The exact counts were measured with the
//! `openai-tokenizer` feature (`docs/reviews/probes/ctx_c3.rs`); the estimate must not fall below 90% of them, so that a page cap
//! holds, nor go above 2.5 times, so that it does not waste the page. Rare ideographs of the main Han block (龘靐齉) are the one
//! known gap: the estimate cannot tell them from common ones.
#![allow(clippy::unwrap_used)]

use ibos_ctx::{FittedTokenizer, Tokenizer};

/// `(name, text, repeats, exact tokens)`
const CASES: &[(&str, &str, usize, usize)] = &[
    ("tamil", "தொடர உள்நுழையவும் வாங்குதல் ", 40, 363),
    ("amharic", "እባክዎ ለመቀጠል ይግቡ ", 40, 1080),
    ("georgian", "გთხოვთ შეხვიდეთ სისტემაში ", 40, 321),
    ("tibetan", "བཀྲ་ཤིས་བདེ་ལེགས་ ", 40, 1040),
    ("lao", "ກະລຸນາເຂົ້າສູ່ລະບົບ ", 40, 1440),
    ("cherokee", "ᎣᏏᏲ ᏙᎯᏧ ", 40, 800),
    ("hebrew niqqud", "שָׁלוֹם עֲלֵיכֶם ", 40, 601),
    ("ext han", "𠀀𠀁𠀂𠀃", 40, 480),
    ("zwj emoji", "👨‍👩‍👧‍👦🏳️‍🌈👩🏽‍💻", 40, 960),
    ("flags", "🇳🇴🇸🇪🇩🇰", 40, 480),
    ("math bold", "𝐇𝐞𝐥𝐥𝐨 𝐖𝐨𝐫𝐥𝐝 ", 40, 880),
    ("fullwidth", "ＨＥＬＬＯ　ｗｏｒｌｄ ", 40, 721),
    ("combining", "Z͑ͫ̓a̴l̵g̷o̸ ", 40, 761),
    ("vietnamese", "Vui lòng đăng nhập để tiếp tục mua hàng ", 40, 401),
    ("short ids", "aB3xQ9 zK2pL7 ", 40, 481),
    ("phone", "+47 912 34 567\n", 40, 360),
    ("spaces", "a          b\t\t\tc ", 40, 201),
    (
        "english prose",
        "The committee has considered the proposal and decided that further investigation is necessary before any final recommendation can be made. ",
        20,
        421,
    ),
    ("turkish", "Alışverişinize devam etmek için lütfen giriş yapın ", 40, 561),
    ("finnish", "Epäjärjestelmällistyttämättömyydellänsäkäänköhän ", 40, 841),
    ("polish", "Zaloguj się, aby kontynuować zakupy w sklepie ", 40, 561),
    ("prices kr", "kr 1 299,00\n", 40, 320),
];

#[test]
fn the_estimate_stays_within_a_range_of_the_exact_count_on_every_script_and_layout() {
    let mut bad = vec![];
    for &(name, text, repeats, exact) in CASES {
        let est = FittedTokenizer.count(&text.repeat(repeats));
        let ratio = est as f64 / exact as f64;
        if !(0.9..=2.5).contains(&ratio) {
            bad.push(format!("{name}: estimate {est}, exact {exact}, ratio {ratio:.2}"));
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}
