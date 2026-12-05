//! Tags: words of the user's own on downloads and torrents ("work", "for Sam"), several
//! to each, to find them by. Tags differing only in case are the same tag; the first
//! spelling given is kept.

use super::*;

/// The longest tag, in characters.
const MAX_LEN: usize = 40;
/// The most tags on one download.
const MAX_TAGS: usize = 20;

/// A tag as kept: spaces trimmed and runs of them made one.
fn clean(tag: &str) -> Result<String, String> {
    let t = tag.split_whitespace().collect::<Vec<_>>().join(" ");
    if t.is_empty() {
        return Err("A tag can't be empty".into());
    }
    if t.chars().count() > MAX_LEN {
        return Err(format!("A tag can have at most {MAX_LEN} characters"));
    }
    if t.chars().any(char::is_control) {
        return Err("A tag can't have control characters".into());
    }
    Ok(t)
}

fn same(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// `tags` with `tag` (unless it has it in some case), in order.
fn with(tags: &mut Vec<String>, tag: &str) {
    if !tags.iter().any(|t| same(t, tag)) {
        tags.push(tag.to_string());
        tags.sort_by_key(|t| t.to_lowercase());
    }
}

impl Manager {
    /// Add and take off tags on downloads. Nothing changes if any download would end up
    /// with too many.
    pub fn set_tags(&self, ids: &[u64], add: Vec<String>, remove: Vec<String>) -> Result<(), String> {
        let add = add.iter().map(|t| clean(t)).collect::<Result<Vec<_>, _>>()?;
        let remove = remove.iter().map(|t| clean(t)).collect::<Result<Vec<_>, _>>()?;
        let mut g = self.lock();
        // The spelling already in use, if the tag is.
        let known: Vec<String> = g.jobs.iter().flat_map(|j| j.tags.iter().cloned()).collect();
        let add: Vec<String> = add.into_iter().map(|t| known.iter().find(|k| same(k, &t)).cloned().unwrap_or(t)).collect();
        let mut changed = Vec::new();
        for j in g.jobs.iter().filter(|j| ids.contains(&j.id)) {
            let mut tags = j.tags.clone();
            tags.retain(|t| !remove.iter().any(|r| same(r, t)));
            for t in &add {
                with(&mut tags, t);
            }
            if tags.len() > MAX_TAGS {
                return Err(format!("A download can have at most {MAX_TAGS} tags"));
            }
            changed.push((j.id, tags));
        }
        for (id, tags) in changed {
            if let Some(j) = g.jobs.iter_mut().find(|j| j.id == id) {
                j.tags = tags;
            }
        }
        self.save(&mut g);
        Ok(())
    }

    /// Rename a tag on every download that has it (it merges with `to` where that is
    /// there already), or with None take it off them all.
    pub fn rename_tag(&self, from: &str, to: Option<String>) -> Result<(), String> {
        let from = clean(from)?;
        let to = to.as_deref().map(clean).transpose()?;
        let mut g = self.lock();
        // Into a tag in use under another spelling: that spelling.
        let to = to.map(|to| {
            g.jobs.iter().flat_map(|j| j.tags.iter()).find(|t| same(t, &to) && !same(t, &from)).cloned().unwrap_or(to)
        });
        for j in g.jobs.iter_mut() {
            if !j.tags.iter().any(|t| same(t, &from)) {
                continue;
            }
            j.tags.retain(|t| !same(t, &from));
            if let Some(to) = &to {
                with(&mut j.tags, to);
            }
        }
        self.save(&mut g);
        Ok(())
    }
}
