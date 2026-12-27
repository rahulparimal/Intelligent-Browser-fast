//! Which processor may see a document's text.
//!
//! This is separate from the access list (who may read a document). A document is either
//! * [`Sensitivity::Confidential`]: its text may go only to this program or to a local model the user has vouched for, never to a
//!   hosted service; or
//! * [`Sensitivity::HostedAllowed`]: the user has said a hosted model may see it.
//!
//! **Unlabelled means confidential.** Labels are keyed by path, so a file that moves loses its label; failing to the safe value
//! makes that harmless. Order of precedence: a label on the document itself; else confidential if the document has an access
//! list; else the longest matching folder rule; else confidential.

use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Sensitivity {
    #[default]
    Confidential,
    HostedAllowed,
}

impl Sensitivity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Confidential => "confidential",
            Self::HostedAllowed => "hosted_allowed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "confidential" => Some(Self::Confidential),
            "hosted_allowed" | "hosted" => Some(Self::HostedAllowed),
            _ => None,
        }
    }

    /// The more restrictive of two labels.
    #[must_use]
    pub fn strictest(self, other: Self) -> Self {
        if self == Self::Confidential || other == Self::Confidential { Self::Confidential } else { Self::HostedAllowed }
    }
}

pub const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS doc_label(path TEXT PRIMARY KEY, label TEXT NOT NULL);
     CREATE TABLE IF NOT EXISTS folder_label(prefix TEXT PRIMARY KEY, label TEXT NOT NULL);";

fn under(path: &str, root: &str) -> bool {
    let root = root.trim_end_matches(['/', '\\']);
    path == root || path.strip_prefix(root).is_some_and(|rest| rest.starts_with('/') || rest.starts_with('\\'))
}

/// The label of each path, in order (see the module note for precedence).
pub fn classify(db: &Connection, paths: &[&str]) -> Result<Vec<Sensitivity>, rusqlite::Error> {
    let mut folders: Vec<(String, Sensitivity)> = {
        let mut st = db.prepare("SELECT prefix, label FROM folder_label")?;
        st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .filter_map(Result::ok)
            .filter_map(|(p, l)| Sensitivity::parse(&l).map(|l| (p, l)))
            .collect()
    };
    folders.sort_by_key(|f| std::cmp::Reverse(f.0.len()));
    let mut by_doc = db.prepare("SELECT label FROM doc_label WHERE path=?1")?;
    let mut has_acl = db.prepare("SELECT EXISTS(SELECT 1 FROM doc_acl WHERE path=?1)")?;
    let mut out = Vec::with_capacity(paths.len());
    for p in paths {
        let explicit: Option<String> = by_doc.query_row(params![p], |r| r.get(0)).ok();
        let label = if let Some(l) = explicit.as_deref().and_then(Sensitivity::parse) {
            l
        } else if has_acl.query_row(params![p], |r| r.get::<_, bool>(0)).unwrap_or(true) {
            Sensitivity::Confidential
        } else {
            folders.iter().find(|(prefix, _)| under(p, prefix)).map_or(Sensitivity::Confidential, |f| f.1)
        };
        out.push(label);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(SCHEMA).unwrap();
        c.execute_batch(crate::acl::SCHEMA).unwrap();
        c
    }

    fn one(c: &Connection, p: &str) -> Sensitivity {
        classify(c, &[p]).unwrap()[0]
    }

    #[test]
    fn unlabelled_is_confidential_and_the_most_specific_rule_wins() {
        let c = db();
        assert_eq!(one(&c, "/docs/a.md"), Sensitivity::Confidential, "no label at all");
        c.execute("INSERT INTO folder_label VALUES('/docs', 'hosted_allowed')", []).unwrap();
        c.execute("INSERT INTO folder_label VALUES('/docs/secret', 'confidential')", []).unwrap();
        assert_eq!(one(&c, "/docs/a.md"), Sensitivity::HostedAllowed);
        assert_eq!(one(&c, "/docs/secret/b.md"), Sensitivity::Confidential, "the longer prefix wins");
        assert_eq!(one(&c, "/docsx/c.md"), Sensitivity::Confidential, "/docsx is not under /docs");
        c.execute("INSERT INTO doc_label VALUES('/docs/secret/b.md', 'hosted_allowed')", []).unwrap();
        assert_eq!(
            one(&c, "/docs/secret/b.md"),
            Sensitivity::HostedAllowed,
            "a label on the document wins over folders"
        );
    }

    #[test]
    fn a_document_with_an_access_list_stays_confidential_unless_released_by_name() {
        let c = db();
        c.execute("INSERT INTO folder_label VALUES('/docs', 'hosted_allowed')", []).unwrap();
        c.execute("INSERT INTO doc_acl VALUES('/docs/hr.md', 'hr')", []).unwrap();
        assert_eq!(
            one(&c, "/docs/hr.md"),
            Sensitivity::Confidential,
            "a folder rule cannot release a restricted document"
        );
        c.execute("INSERT INTO doc_label VALUES('/docs/hr.md', 'hosted_allowed')", []).unwrap();
        assert_eq!(one(&c, "/docs/hr.md"), Sensitivity::HostedAllowed);
    }

    #[test]
    fn strictest_label_wins_and_labels_round_trip() {
        use Sensitivity::{Confidential, HostedAllowed};
        assert_eq!(HostedAllowed.strictest(HostedAllowed), HostedAllowed);
        assert_eq!(HostedAllowed.strictest(Confidential), Confidential);
        assert_eq!(Sensitivity::parse(Confidential.as_str()), Some(Confidential));
        assert_eq!(Sensitivity::parse("hosted"), Some(HostedAllowed));
        assert_eq!(Sensitivity::parse("public"), None);
    }
}
