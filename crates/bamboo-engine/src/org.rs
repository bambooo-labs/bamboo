// SPDX-License-Identifier: Elastic-2.0
//! Organisation membership under `MB/`: teams arranged in a tree, and who
//! belongs to which team.
//!
//! Records carry a visibility (`team:<id>`), never a list of readers, so
//! who may read them is decided when a statement runs: [`effective_scope`]
//! adds the caller's memberships to the teams their token grants, then the
//! parents of all of those. A person who moves teams therefore sees the new
//! team's memories and loses the old team's at once, and no memory is
//! rewritten. A sub-team's members read its parent's memories; a parent's
//! members do not read the sub-team's. Inherited teams are readable only:
//! publishing to a team still needs membership of it.
//!
//! Membership is stored in each partition, like the memories it guards;
//! the `org.*` procedures change it and only administrators may call them.

use crate::graph::GraphTx;
use crate::kv::KvRead;
use bamboo_core::error::{BambooError, Result};
use bamboo_core::keys::{
    mb_last_segment, member_key, member_prefix, roster_key, roster_prefix, team_key, P_MB_ROSTER,
    P_MB_TEAM,
};
use bamboo_core::model::{decode_record, encode_record};
use bamboo_core::ScopeSet;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Deepest team tree followed; a deeper chain is cut off there.
pub const MAX_TEAM_DEPTH: usize = 32;
/// Most teams one principal may belong to directly.
pub const MAX_MEMBERSHIPS: usize = 1_024;
/// Most rows `org.teams` / `org.members` return.
pub const MAX_LISTED: usize = 100_000;

/// `MB/t/{team}`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamRecord {
    pub parent: Option<String>,
}

/// A team's record, if it exists.
pub async fn team(kv: &dyn KvRead, name: &str) -> Result<Option<TeamRecord>> {
    match kv.get(&team_key(name)?).await? {
        Some(b) => Ok(Some(decode_record(&b)?)),
        None => Ok(None),
    }
}

/// The teams a principal belongs to through `MB/m/`.
pub async fn memberships(kv: &dyn KvRead, principal: &str) -> Result<BTreeSet<String>> {
    if principal.is_empty() || principal.contains(['/', '\0']) {
        // Such a name cannot have memberships (keys could not hold it).
        return Ok(BTreeSet::new());
    }
    kv.scan_prefix(&member_prefix(principal)?, MAX_MEMBERSHIPS)
        .await?
        .iter()
        .map(|(k, _)| mb_last_segment(k))
        .collect()
}

/// `scope` with the caller's memberships added to `teams`, and the parents
/// of every team in `inherited`. Administrators are returned unchanged.
pub async fn effective_scope(kv: &dyn KvRead, scope: &ScopeSet) -> Result<ScopeSet> {
    if scope.admin {
        return Ok(scope.clone());
    }
    let mut out = scope.clone();
    out.teams.extend(memberships(kv, &scope.principal).await?);
    for t in &out.teams {
        let mut cur = t.clone();
        for _ in 0..MAX_TEAM_DEPTH {
            if cur.contains(['/', '\0']) || cur.is_empty() {
                break;
            }
            let Some(parent) = team(kv, &cur).await?.and_then(|r| r.parent) else {
                break;
            };
            if !out.inherited.insert(parent.clone()) {
                break;
            }
            cur = parent;
        }
    }
    let direct = out.teams.clone();
    out.inherited.retain(|t| !direct.contains(t));
    Ok(out)
}

/// Create a team or move it under another (`parent: None` = a top-level
/// team). Refuses a parent that does not exist or that would make a cycle.
pub async fn set_team(tx: &mut GraphTx, name: &str, parent: Option<&str>) -> Result<()> {
    let key = team_key(name)?;
    if let Some(p) = parent {
        if p == name {
            return Err(BambooError::InvalidArgument(format!(
                "team `{name}` cannot be its own parent"
            )));
        }
        if team(tx, p).await?.is_none() {
            return Err(BambooError::NotFound(format!("team `{p}` does not exist")));
        }
        let mut cur = p.to_string();
        for _ in 0..MAX_TEAM_DEPTH {
            let Some(up) = team(tx, &cur).await?.and_then(|r| r.parent) else {
                break;
            };
            if up == name {
                return Err(BambooError::InvalidArgument(format!(
                    "team `{p}` is inside `{name}`; it cannot be its parent"
                )));
            }
            cur = up;
        }
        if depth(tx, p).await? + 1 >= MAX_TEAM_DEPTH {
            return Err(BambooError::InvalidArgument(format!(
                "teams nest at most {MAX_TEAM_DEPTH} deep"
            )));
        }
    }
    let rec = TeamRecord {
        parent: parent.map(str::to_string),
    };
    tx.put(key, encode_record(&rec)?);
    Ok(())
}

/// How many ancestors `name` has.
async fn depth(kv: &dyn KvRead, name: &str) -> Result<usize> {
    let mut d = 0;
    let mut cur = name.to_string();
    while let Some(up) = team(kv, &cur).await?.and_then(|r| r.parent) {
        d += 1;
        if d >= MAX_TEAM_DEPTH {
            break;
        }
        cur = up;
    }
    Ok(d)
}

/// Add `principal` to `team`, which must exist. Returns `false` when they
/// already belonged to it.
pub async fn add_member(tx: &mut GraphTx, principal: &str, team_name: &str) -> Result<bool> {
    let key = member_key(principal, team_name)?;
    if team(tx, team_name).await?.is_none() {
        return Err(BambooError::NotFound(format!(
            "team `{team_name}` does not exist"
        )));
    }
    if tx.get(&key).await?.is_some() {
        return Ok(false);
    }
    if memberships(tx, principal).await?.len() >= MAX_MEMBERSHIPS {
        return Err(BambooError::ResourceLimit(format!(
            "`{principal}` already belongs to {MAX_MEMBERSHIPS} teams"
        )));
    }
    tx.put(key, Vec::new());
    tx.put(roster_key(team_name, principal)?, Vec::new());
    Ok(true)
}

/// Remove `principal` from `team`. Returns `false` when they did not
/// belong to it.
pub async fn remove_member(tx: &mut GraphTx, principal: &str, team_name: &str) -> Result<bool> {
    let key = member_key(principal, team_name)?;
    if tx.get(&key).await?.is_none() {
        return Ok(false);
    }
    tx.delete(key);
    tx.delete(roster_key(team_name, principal)?);
    Ok(true)
}

/// Every team with its parent, by name.
pub async fn teams(kv: &dyn KvRead) -> Result<Vec<(String, Option<String>)>> {
    let mut out = Vec::new();
    for (k, v) in kv.scan_prefix(P_MB_TEAM, MAX_LISTED).await? {
        let rec: TeamRecord = decode_record(&v)?;
        out.push((mb_last_segment(&k)?, rec.parent));
    }
    Ok(out)
}

/// `(principal, team)` for one team's members, or for every team.
pub async fn members(kv: &dyn KvRead, team_name: Option<&str>) -> Result<Vec<(String, String)>> {
    let prefix = match team_name {
        Some(t) => roster_prefix(t)?,
        None => P_MB_ROSTER.to_vec(),
    };
    let mut out = Vec::new();
    for (k, _) in kv.scan_prefix(&prefix, MAX_LISTED).await? {
        let rest = std::str::from_utf8(&k[P_MB_ROSTER.len()..])
            .map_err(|_| BambooError::InvalidKey("membership key is not UTF-8".into()))?;
        let (t, p) = rest
            .split_once('/')
            .ok_or_else(|| BambooError::InvalidKey("malformed membership key".into()))?;
        out.push((p.to_string(), t.to_string()));
    }
    Ok(out)
}
