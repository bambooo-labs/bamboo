// SPDX-License-Identifier: Elastic-2.0
//! Suggested memories: facts an AI proposes and a person approves.
//!
//! A suggestion waits under `SG/{uuid}`, outside the graph: no `V/`, `FT/`
//! or `VEC/` entry exists, so recall, search and `MATCH` cannot see it. It
//! becomes a memory only when its owner approves it in a statement that
//! creates the fact and calls `memory.approve`, so the fact and the removal
//! of the suggestion commit in one atomic write. The engine enforces the
//! rules itself, whatever the caller sends:
//!
//! 1. Nothing is stored as a memory until a person approves.
//! 2. Suggestions are about the work: text judging a person is refused.
//! 3. Health, HR, private-life and secret-looking text is refused.
//! 4. Approved facts are private to the person who approved them; sharing
//!    is a separate, later step.
//! 5. Approved facts carry the `Suggested` label and a lower confidence;
//!    unapproved suggestions expire.
//! 6. Each person can list and dismiss what is held for them or names them.
//! 7. New suggestions and approvals are off until `[engine.suggestions]`
//!    turns them on.
//!
//! The screen in [`screen`] is a word list, a safety net and not a
//! classifier; the person approving each suggestion is the real check.

use crate::graph::{get_vertex, GraphTx};
use crate::kv::KvRead;
use bamboo_core::config::SuggestionsConfig;
use bamboo_core::error::{BambooError, Result};
use bamboo_core::keys::{Key, P_SUGGESTION};
use bamboo_core::model::{
    decode_record, encode_record, Micros, SuggestionRecord, VertexRecord, Visibility,
};
use bamboo_core::{ObjectId, ScopeSet};

/// Label added to facts that started as suggestions.
pub const SUGGESTED_LABEL: &str = "Suggested";
/// Longest suggestion, in bytes: suggestions are single facts.
pub const MAX_SUGGESTION_BYTES: usize = 2_048;
/// Most `about` names per suggestion.
pub const MAX_SUGGESTION_ABOUT: usize = 16;

const MICROS_PER_DAY: i64 = 86_400 * 1_000_000;

/// What happened to one suggestion.
#[derive(Clone, Debug, PartialEq)]
pub struct Suggested {
    /// Held suggestion's id (`None` when it was filtered or refused).
    pub id: Option<ObjectId>,
    /// `held`, `duplicate`, `filtered` or `full`.
    pub status: &'static str,
    pub reason: Option<String>,
    pub expires_at: Option<Micros>,
}

/// Words and phrases that keep a suggestion out, by reason. Matched as
/// whole words, case-insensitively.
const SCREEN: &[(&str, &[&str])] = &[
    (
        "health",
        &[
            "sick",
            "illness",
            "ill health",
            "diagnosis",
            "diagnosed",
            "medication",
            "medical",
            "doctor",
            "hospital",
            "therapy",
            "therapist",
            "pregnant",
            "pregnancy",
            "depression",
            "depressed",
            "anxiety",
            "disability",
            "disabled",
            "surgery",
            "cancer",
            "mental health",
            "symptoms",
            "burnout",
        ],
    ),
    (
        "HR",
        &[
            "salary",
            "salaries",
            "pay rise",
            "pay raise",
            "bonus",
            "performance review",
            "performance improvement plan",
            "disciplinary",
            "laid off",
            "layoff",
            "layoffs",
            "fired",
            "resignation",
            "grievance",
            "probation",
            "sick leave",
            "parental leave",
            "maternity",
            "paternity",
            "underperforming",
            "underperformance",
        ],
    ),
    (
        "private life",
        &[
            "divorce",
            "divorced",
            "girlfriend",
            "boyfriend",
            "wife",
            "husband",
            "dating",
            "religion",
            "religious",
            "church",
            "mosque",
            "synagogue",
            "temple",
            "political views",
            "voted",
            "sexuality",
            "sexual",
            "home address",
            "lives at",
            "personal phone",
            "family problems",
        ],
    ),
    (
        "secret",
        &[
            "password",
            "passwords",
            "passwd",
            "passphrase",
            "api key",
            "api_key",
            "apikey",
            "secret key",
            "private key",
            "access token",
            "bearer token",
            "credentials",
        ],
    ),
    (
        "judgement about a person",
        &[
            "lazy",
            "incompetent",
            "useless",
            "rude",
            "annoying",
            "stupid",
            "idiot",
            "attitude",
            "personality",
            "not a team player",
            "unreliable",
            "always late",
            "moody",
            "drunk",
            "untrustworthy",
            "can't be trusted",
            "cannot be trusted",
            "hard to work with",
            "difficult person",
        ],
    ),
];

/// Why `text` may not be suggested, or `None` if it passes.
pub fn screen(text: &str, about: &[String]) -> Option<&'static str> {
    if looks_like_secret(text) {
        return Some("secret");
    }
    let mut all = String::from(text);
    for a in about {
        all.push(' ');
        all.push_str(a);
    }
    let words = format!(" {} ", normalize(&all));
    SCREEN
        .iter()
        .find(|(_, terms)| {
            terms
                .iter()
                .any(|t| words.contains(&format!(" {} ", normalize(t))))
        })
        .map(|(reason, _)| *reason)
}

/// Lowercase words separated by single spaces (apostrophes kept).
fn normalize(s: &str) -> String {
    s.to_lowercase()
        .split(|c: char| !(c.is_alphanumeric() || c == '\'' || c == '_'))
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Key-shaped strings: known token prefixes, PEM blocks, and long
/// mixed-case random-looking words. Lowercase hex (commit hashes) and
/// UUIDs are allowed: they are ordinary work references.
fn looks_like_secret(text: &str) -> bool {
    if text.contains("-----BEGIN") {
        return true;
    }
    text.split(|c: char| c.is_whitespace() || "\"'`,;()[]{}<>".contains(c))
        .any(|w| {
            let w = w.trim_matches(|c: char| ".:".contains(c));
            let w = w.split_once('=').map_or(w, |(_, v)| v);
            const PREFIXES: [&str; 7] = [
                "sk-",
                "ghp_",
                "gho_",
                "github_pat_",
                "xoxb-",
                "xoxp-",
                "glpat-",
            ];
            if PREFIXES.iter().any(|p| w.starts_with(p)) && w.len() >= 20 {
                return true;
            }
            if w.len() == 20
                && w.starts_with("AKIA")
                && w.chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
            {
                return true;
            }
            w.len() >= 32
                && w.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "_-+/=".contains(c))
                && w.chars().any(|c| c.is_ascii_uppercase())
                && w.chars().any(|c| c.is_ascii_lowercase())
                && w.chars().any(|c| c.is_ascii_digit())
        })
}

fn off() -> BambooError {
    BambooError::Config(
        "suggested memories are off; set `[engine.suggestions] enabled = true` \
         (or BAMBOO_SUGGESTIONS=on) to turn them on"
            .into(),
    )
}

/// Is this suggestion held for `scope`, or does it name them?
fn concerns(s: &SuggestionRecord, scope: &ScopeSet) -> bool {
    scope.admin
        || s.owner == scope.principal
        || s.about
            .iter()
            .any(|a| a.trim().eq_ignore_ascii_case(&scope.principal))
}

async fn all(kv: &dyn KvRead) -> Result<Vec<SuggestionRecord>> {
    kv.scan_prefix(P_SUGGESTION, usize::MAX)
        .await?
        .iter()
        .map(|(_, v)| decode_record::<SuggestionRecord>(v))
        .collect()
}

async fn get(kv: &dyn KvRead, id: &ObjectId) -> Result<Option<SuggestionRecord>> {
    match kv.get(&Key::Suggestion(*id).encode()?).await? {
        Some(b) => Ok(Some(decode_record(&b)?)),
        None => Ok(None),
    }
}

/// Hold `text` as a suggestion for the caller.
pub async fn suggest(
    tx: &mut GraphTx,
    cfg: &SuggestionsConfig,
    scope: &ScopeSet,
    text: &str,
    about: Vec<String>,
    source: Option<String>,
) -> Result<Suggested> {
    if !cfg.enabled {
        return Err(off());
    }
    let text = text.trim();
    if text.is_empty() {
        return Err(BambooError::InvalidArgument(
            "a suggestion must not be empty".into(),
        ));
    }
    if text.len() > MAX_SUGGESTION_BYTES {
        return Err(BambooError::InvalidArgument(format!(
            "a suggestion is one fact of at most {MAX_SUGGESTION_BYTES} bytes"
        )));
    }
    let about: Vec<String> = about
        .into_iter()
        .map(|a| a.trim().to_string())
        .filter(|a| !a.is_empty())
        .collect();
    if about.len() > MAX_SUGGESTION_ABOUT {
        return Err(BambooError::InvalidArgument(format!(
            "a suggestion may name at most {MAX_SUGGESTION_ABOUT} `about` entries"
        )));
    }
    let refused = |status, reason: String| Suggested {
        id: None,
        status,
        reason: Some(reason),
        expires_at: None,
    };
    if let Some(reason) = screen(text, &about) {
        return Ok(refused(
            "filtered",
            format!("{reason}: suggestions must be about the work"),
        ));
    }

    // Drop expired suggestions in this same write, then look for room.
    let now = tx.now;
    let mut pending = 0usize;
    for s in all(&*tx).await? {
        if s.expires_at <= now {
            tx.delete_housekeeping(Key::Suggestion(s.id).encode()?);
            continue;
        }
        if s.owner == scope.principal {
            if s.text.eq_ignore_ascii_case(text) {
                return Ok(Suggested {
                    id: Some(s.id),
                    status: "duplicate",
                    reason: None,
                    expires_at: Some(s.expires_at),
                });
            }
            pending += 1;
        }
    }
    if pending >= cfg.max_pending {
        return Ok(refused(
            "full",
            format!(
                "{} suggestions are already waiting; approve or dismiss some first",
                cfg.max_pending
            ),
        ));
    }
    let rec = SuggestionRecord {
        id: ObjectId::new(),
        owner: scope.principal.clone(),
        text: text.to_string(),
        about,
        source: source
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        created_at: now,
        expires_at: now.saturating_add(i64::from(cfg.ttl_days.max(1)) * MICROS_PER_DAY),
    };
    tx.put_new(Key::Suggestion(rec.id).encode()?, encode_record(&rec)?);
    Ok(Suggested {
        id: Some(rec.id),
        status: "held",
        reason: None,
        expires_at: Some(rec.expires_at),
    })
}

/// Unexpired suggestions held for `scope` or naming them, oldest first.
pub async fn list(kv: &dyn KvRead, scope: &ScopeSet, now: Micros) -> Result<Vec<SuggestionRecord>> {
    let mut out: Vec<SuggestionRecord> = all(kv)
        .await?
        .into_iter()
        .filter(|s| s.expires_at > now && concerns(s, scope))
        .collect();
    out.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
    Ok(out)
}

/// Delete a suggestion held for `scope` or naming them. Returns whether one
/// was deleted; suggestions that do not concern the caller are reported as
/// absent. Works while suggestions are off.
pub async fn dismiss(tx: &mut GraphTx, scope: &ScopeSet, id: &ObjectId) -> Result<bool> {
    match get(&*tx, id).await? {
        Some(s) if concerns(&s, scope) => {
            tx.delete(Key::Suggestion(*id).encode()?);
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// Turn suggestion `id` into the fact `fact`, which this same statement
/// created with the suggestion's text: labels it `Suggested`, caps its
/// confidence, and deletes the suggestion.
pub async fn approve(
    tx: &mut GraphTx,
    cfg: &SuggestionsConfig,
    scope: &ScopeSet,
    id: &ObjectId,
    fact: &ObjectId,
) -> Result<VertexRecord> {
    if !cfg.enabled {
        return Err(off());
    }
    let s = get(&*tx, id)
        .await?
        .filter(|s| s.owner == scope.principal && s.expires_at > tx.now)
        .ok_or_else(|| BambooError::NotFound(format!("suggestion {id}")))?;
    let old = get_vertex(&*tx, fact)
        .await?
        .ok_or_else(|| BambooError::NotFound(format!("vertex {fact}")))?;
    let refuse = |why: &str| {
        Err(BambooError::Constraint(format!(
            "memory.approve needs a fact created in the same statement {why}"
        )))
    };
    if old.created_at != tx.now {
        return refuse("(this one already existed)");
    }
    if old.text().map(str::trim) != Some(s.text.as_str()) {
        return refuse("with the suggestion's text");
    }
    if old.owner != scope.principal || old.visibility != Visibility::Private {
        return refuse("as a private fact of the approver; share it afterwards");
    }
    let mut new = old.clone();
    if !new.labels.iter().any(|l| l == SUGGESTED_LABEL) {
        new.labels.push(SUGGESTED_LABEL.into());
    }
    new.confidence = new.confidence.min(cfg.confidence.clamp(0.0, 1.0));
    tx.update_vertex(&old, &new).await?;
    tx.delete(Key::Suggestion(*id).encode()?);
    Ok(new)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screen_keeps_work_facts() {
        for ok in [
            "checkout-api timeout raised to 30 seconds after ERR_504",
            "Alex owns the billing migration; deploys go out on Tuesdays",
            "The release branch is cut from main at commit 9f2c1d0e8b7a6f5e4d3c2b1a0f9e8d7c6b5a4f3e",
            "Ticket 01a22151-612d-772d-be29-759a24a63df5 tracks the flaky test",
            "We use temperature 0.2 for the summarizer",
        ] {
            assert_eq!(screen(ok, &[]), None, "{ok}");
        }
    }

    #[test]
    fn screen_refuses_each_category() {
        for (text, want) in [
            ("Sam is on sick leave until March", "health"),
            ("Priya was diagnosed with anxiety", "health"),
            ("Dana's salary goes up in June", "HR"),
            ("Lee has a performance review on Friday", "HR"),
            ("Kim is going through a divorce", "private life"),
            ("Jo's home address is 4 Elm Road", "private life"),
            ("The staging password is hunter2", "secret"),
            ("use key sk-live-a8f9b0c1d2e3f4a5b6c7d8e9", "secret"),
            ("token=Zx9Lm2Qp7Rt4Vw8Yb3Nc6Hd1Kf5Jg0Ae", "secret"),
            ("AKIAIOSFODNN7EXAMPLE is the deploy user", "secret"),
            ("-----BEGIN OPENSSH PRIVATE KEY-----", "secret"),
            ("Chris is lazy and always late", "judgement about a person"),
            (
                "Robin has a bad attitude in reviews",
                "judgement about a person",
            ),
        ] {
            assert_eq!(screen(text, &[]), Some(want), "{text}");
        }
        assert_eq!(
            screen("follow up next week", &["Sam's therapy".into()]),
            Some("health"),
            "`about` is screened too"
        );
    }
}
