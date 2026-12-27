#![allow(clippy::unwrap_used, clippy::expect_used)]
//! The result cache never serves a stale or foreign answer.

use std::path::Path;

use ibos_mem::MemoryBudget;
use ibos_search::acl::Access;
use ibos_search::sensitivity::Sensitivity;
use ibos_search::{IndexOptions, LiteStore};

fn store(dir: &Path) -> (LiteStore, String) {
    let docs = dir.join("docs");
    std::fs::create_dir_all(&docs).unwrap();
    std::fs::write(docs.join("plan.txt"), "The acquisition plan names the target company and the price").unwrap();
    std::fs::write(docs.join("menu.txt"), "The canteen menu this week has soup and the usual price list").unwrap();
    let s = LiteStore::open(Some(&dir.join("i.db")), None).unwrap();
    s.index_path(&docs, IndexOptions::default(), None).unwrap();
    let plan = docs.canonicalize().unwrap().join("plan.txt").to_string_lossy().into_owned();
    (s, plan)
}

fn titles(s: &LiteStore, q: &str, who: &Access) -> Vec<String> {
    s.search_as(q, None, None, who)
        .unwrap()
        .into_iter()
        .map(|h| h.path.rsplit('/').next().unwrap().to_owned())
        .collect()
}

#[test]
fn a_repeated_search_is_answered_from_memory() {
    let t = tempfile::tempdir().unwrap();
    let (s, _) = store(t.path());
    let anyone = Access::anonymous();
    let first = s.search_as("acquisition price", None, None, &anyone).unwrap();
    let again = s.search_as("acquisition price", None, None, &anyone).unwrap();
    assert_eq!(first, again);
    let st = s.cache_stats();
    assert_eq!((st.hits, st.entries), (1, 1), "{st:?}");
}

#[test]
fn a_label_change_is_seen_by_the_very_next_search() {
    let t = tempfile::tempdir().unwrap();
    let (s, plan) = store(t.path());
    let anyone = Access::anonymous();
    let before = s.search_as("acquisition", None, None, &anyone).unwrap();
    assert_eq!(before[0].sensitivity, Sensitivity::Confidential);
    assert_eq!(s.search_as("acquisition", None, None, &anyone).unwrap(), before, "cached");
    s.set_doc_label(&plan, Some(Sensitivity::HostedAllowed)).unwrap();
    let after = s.search_as("acquisition", None, None, &anyone).unwrap();
    assert_eq!(after[0].sensitivity, Sensitivity::HostedAllowed);
    s.set_doc_label(&plan, Some(Sensitivity::Confidential)).unwrap();
    assert_eq!(s.search_as("acquisition", None, None, &anyone).unwrap()[0].sensitivity, Sensitivity::Confidential);
}

#[test]
fn an_access_list_change_is_seen_by_the_very_next_search() {
    let t = tempfile::tempdir().unwrap();
    let (s, plan) = store(t.path());
    let alice = Access::new(["alice"]);
    assert_eq!(titles(&s, "acquisition", &alice), ["plan.txt"]);
    assert_eq!(titles(&s, "acquisition", &alice), ["plan.txt"], "cached");
    s.set_acl(&plan, &["bob"]).unwrap();
    assert!(titles(&s, "acquisition", &alice).is_empty(), "alice lost access: the cached answer must be gone");
    assert_eq!(titles(&s, "acquisition", &Access::new(["bob"])), ["plan.txt"]);
    s.clear_acl(&plan).unwrap();
    assert_eq!(titles(&s, "acquisition", &alice), ["plan.txt"]);
}

#[test]
fn two_callers_never_share_an_entry() {
    let t = tempfile::tempdir().unwrap();
    let (s, plan) = store(t.path());
    s.set_acl(&plan, &["alice"]).unwrap();
    let (alice, bob) = (Access::new(["alice"]), Access::new(["bob"]));
    assert_eq!(titles(&s, "acquisition", &alice), ["plan.txt"]);
    assert!(titles(&s, "acquisition", &bob).is_empty(), "bob must not get alice's cached answer");
    assert!(titles(&s, "acquisition", &Access::anonymous()).is_empty());
    assert_eq!(s.cache_stats().entries, 3);
    // the order of principals changes nothing, and a closed policy is its own entry
    let ab = Access::new(["bob", "alice"]);
    let ba = Access::new(["alice", "bob"]);
    assert_eq!(titles(&s, "acquisition", &ab), ["plan.txt"]);
    let hits = s.cache_stats().hits;
    assert_eq!(titles(&s, "acquisition", &ba), ["plan.txt"]);
    assert_eq!(s.cache_stats().hits, hits + 1);
    let closed = Access::new(["bob"]).with_policy(ibos_search::acl::Policy::Closed);
    assert!(titles(&s, "price", &closed).is_empty(), "closed policy hides what has no list");
    assert!(!titles(&s, "price", &bob).is_empty());
}

#[test]
fn a_change_made_by_another_program_is_seen() {
    let t = tempfile::tempdir().unwrap();
    let (s, plan) = store(t.path());
    let anyone = Access::anonymous();
    assert_eq!(titles(&s, "acquisition", &anyone), ["plan.txt"]);
    assert_eq!(titles(&s, "acquisition", &anyone), ["plan.txt"]);
    let other = rusqlite::Connection::open(t.path().join("i.db")).unwrap();
    other.execute("INSERT INTO doc_acl(path, principal) VALUES(?1, 'carol')", [&plan]).unwrap();
    drop(other);
    assert!(titles(&s, "acquisition", &anyone).is_empty());
}

#[test]
fn the_cache_is_bounded_and_yields_under_memory_pressure() {
    let t = tempfile::tempdir().unwrap();
    let (s, _) = store(t.path());
    let anyone = Access::anonymous();
    for i in 0..400 {
        s.search_as(&format!("price acquisition term{i}"), None, None, &anyone).unwrap();
    }
    let st = s.cache_stats();
    assert!(st.entries <= 256 && st.bytes <= 4 << 20, "{st:?}");
    // a budget already at its limit: nothing is kept, and what was kept is dropped
    s.set_memory_budget(MemoryBudget::new(0, 0));
    assert_eq!(s.cache_stats().entries, 0);
    s.search_as("price acquisition", None, None, &anyone).unwrap();
    assert_eq!(s.cache_stats().entries, 0);
    // and with room again, results are kept
    let budget = MemoryBudget::new(8 << 20, 16 << 20);
    s.set_memory_budget(budget.clone());
    s.search_as("price acquisition", None, None, &anyone).unwrap();
    s.search_as("price acquisition", None, None, &anyone).unwrap();
    assert!(budget.used() > 0 && s.cache_stats().entries >= 1);
    s.clear_result_cache();
    assert_eq!(budget.used(), 0, "entries give their bytes back");
}
