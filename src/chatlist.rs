//! Builds the rows of the chat list: ordinary chats, and communities that
//! fold open to show their groups right below them.

use std::collections::{HashMap, HashSet};

use crate::format;
use crate::store::{Chat, Data, GroupKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowKind {
    Chat,
    /// A community header; its groups follow when it is open.
    Community,
    /// A group shown under its open community.
    Member,
}

/// Which chats the list shows, picked in the side rail.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Filter {
    #[default]
    All,
    Unread,
    Groups,
    /// Only archived chats; every other filter leaves them out.
    Archived,
}

impl Filter {
    fn keeps(self, chat: &Chat) -> bool {
        match self {
            Filter::Archived => chat.archived,
            _ if chat.archived => false,
            Filter::All => true,
            Filter::Unread => chat.unread > 0,
            Filter::Groups => chat.is_group(),
        }
    }
}

#[derive(Debug)]
pub struct Row<'a> {
    pub chat: &'a Chat,
    pub kind: RowKind,
    /// For communities: open, groups listed below.
    pub expanded: bool,
    /// For communities: number of groups.
    pub members: usize,
    /// Unread messages, for a community those of all its unmuted groups.
    pub unread: u32,
    pub last_ts: i64,
    pub muted: bool,
    /// For communities: the most recent group, for the preview line.
    pub latest: Option<&'a Chat>,
}

impl<'a> Row<'a> {
    /// A row for one chat on its own, like the open chat's header.
    pub fn single(chat: &'a Chat, now: i64) -> Self {
        Self::chat(chat, RowKind::Chat, now)
    }

    fn chat(chat: &'a Chat, kind: RowKind, now: i64) -> Self {
        Row {
            chat,
            kind,
            expanded: false,
            members: 0,
            unread: chat.unread,
            last_ts: chat.last_ts,
            muted: chat.muted(now),
            latest: None,
        }
    }
}

/// `query` must already be folded with [`format::fold`]. While searching or
/// showing only unread chats, communities with a match open by themselves
/// and show only what matched.
pub fn build<'a>(
    data: &'a Data,
    query: &str,
    filter: Filter,
    expanded: &HashSet<String>,
    now: i64,
) -> Vec<Row<'a>> {
    let searching = !query.trim().is_empty();
    let mut members: HashMap<&str, Vec<&Chat>> = HashMap::new();
    let mut top: Vec<Row> = Vec::new();

    for chat in data.chats.values().filter(|c| c.visible()) {
        match chat.parent.as_deref().filter(|p| data.chats.contains_key(*p)) {
            Some(parent) => members.entry(parent).or_default().push(chat),
            None => {
                if filter.keeps(chat) && format::matches(chat, query) {
                    top.push(Row::chat(chat, RowKind::Chat, now));
                }
            }
        }
    }

    let mut groups_of: HashMap<&str, Vec<&Chat>> = HashMap::new();
    for (parent_id, mut list) in members {
        let parent = &data.chats[parent_id];
        let community_matches = data
            .community_name(list[0])
            .is_some_and(|name| !searching || format::fold(&name).contains(query.trim()));
        if searching && !community_matches {
            list.retain(|c| format::matches(c, query));
        }
        list.retain(|c| filter.keeps(c));
        if list.is_empty() {
            continue;
        }
        // Announcements first, like WhatsApp, then newest first.
        list.sort_by(|a, b| {
            (b.kind == GroupKind::Announcement)
                .cmp(&(a.kind == GroupKind::Announcement))
                .then(b.last_ts.cmp(&a.last_ts))
                .then(a.id.cmp(&b.id))
        });
        let latest = list.iter().copied().max_by_key(|c| c.last_ts);
        let unmuted = list.iter().filter(|c| !c.muted(now));
        top.push(Row {
            chat: parent,
            kind: RowKind::Community,
            expanded: searching || filter == Filter::Unread || expanded.contains(parent_id),
            members: list.len(),
            unread: unmuted.map(|c| c.unread).sum(),
            last_ts: latest.map_or(0, |c| c.last_ts),
            muted: list.iter().all(|c| c.muted(now)),
            latest,
        });
        groups_of.insert(parent_id, list);
    }

    top.sort_by(|a, b| b.last_ts.cmp(&a.last_ts).then_with(|| a.chat.id.cmp(&b.chat.id)));

    let mut rows = Vec::with_capacity(top.len());
    for row in top {
        let open = row.kind == RowKind::Community && row.expanded;
        let id = row.chat.id.as_str();
        rows.push(row);
        if open {
            for chat in groups_of.remove(id).unwrap_or_default() {
                rows.push(Row::chat(chat, RowKind::Member, now));
            }
        }
    }
    rows
}

/// Chats pinned in WhatsApp, shown as tiles above the list.
pub fn pinned(data: &Data) -> Vec<&Chat> {
    let mut chats: Vec<&Chat> = data
        .chats
        .values()
        .filter(|c| c.pinned > 0 && !c.archived && c.kind != GroupKind::Community)
        .collect();
    chats.sort_by(|a, b| b.pinned.cmp(&a.pinned).then_with(|| a.id.cmp(&b.id)));
    chats
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::MUTED_FOREVER;

    fn add(d: &mut Data, id: &str, name: &str, kind: GroupKind, parent: Option<&str>, ts: i64, unread: u32) {
        let c = d.chat_mut(id);
        c.name = Some(name.into());
        c.kind = kind;
        c.parent = parent.map(Into::into);
        c.last_ts = ts;
        c.unread = unread;
    }

    fn sample() -> Data {
        let mut d = Data::default();
        add(&mut d, "c@g.us", "Core Team", GroupKind::Community, None, 0, 0);
        add(&mut d, "a@g.us", "Core Team", GroupKind::Announcement, Some("c@g.us"), 10, 1);
        add(&mut d, "g@g.us", "Genel", GroupKind::Subgroup, Some("c@g.us"), 50, 2);
        add(&mut d, "f@g.us", "Foundry", GroupKind::Subgroup, Some("c@g.us"), 30, 4);
        add(&mut d, "1@s.whatsapp.net", "Ayşe", GroupKind::Plain, None, 40, 0);
        add(&mut d, "2@s.whatsapp.net", "Annem", GroupKind::Plain, None, 60, 0);
        d
    }

    fn names(rows: &[Row]) -> Vec<String> {
        rows.iter()
            .map(|r| match r.kind {
                RowKind::Chat => r.chat.display_name(),
                RowKind::Community => format!("[{}]", r.chat.display_name()),
                RowKind::Member => format!("  {}", r.chat.display_name()),
            })
            .collect()
    }

    #[test]
    fn closed_community_is_one_row_sorted_by_its_newest_group() {
        let d = sample();
        let rows = build(&d, "", Filter::All, &HashSet::new(), 0);
        assert_eq!(names(&rows), ["Annem", "[Core Team]", "Ayşe"]);
        let community = &rows[1];
        assert_eq!((community.members, community.unread, community.last_ts), (3, 7, 50));
        assert_eq!(community.latest.unwrap().id, "g@g.us");
    }

    #[test]
    fn open_community_lists_groups_below_announcements_first() {
        let d = sample();
        let open = HashSet::from(["c@g.us".to_string()]);
        let rows = build(&d, "", Filter::All, &open, 0);
        assert_eq!(names(&rows), ["Annem", "[Core Team]", "  Duyurular", "  Genel", "  Foundry", "Ayşe"]);
        assert!(rows[1].expanded);
    }

    #[test]
    fn muted_groups_do_not_add_to_the_community_badge() {
        let mut d = sample();
        d.chat_mut("f@g.us").muted_until = MUTED_FOREVER;
        let rows = build(&d, "", Filter::All, &HashSet::new(), 0);
        assert_eq!(rows[1].unread, 3);
        assert!(!rows[1].muted);
    }

    #[test]
    fn search_opens_communities_with_matches() {
        let d = sample();
        let rows = build(&d, &format::fold("foundry"), Filter::All, &HashSet::new(), 0);
        assert_eq!(names(&rows), ["[Core Team]", "  Foundry"]);
        // The community name finds all its groups.
        let rows = build(&d, &format::fold("core"), Filter::All, &HashSet::new(), 0);
        assert_eq!(names(&rows), ["[Core Team]", "  Duyurular", "  Genel", "  Foundry"]);
        assert!(build(&d, "zzz", Filter::All, &HashSet::new(), 0).is_empty());
    }

    #[test]
    fn filters() {
        let d = sample();
        let rows = build(&d, "", Filter::Unread, &HashSet::new(), 0);
        // Only groups with unread messages, community opened to show them.
        assert_eq!(names(&rows), ["[Core Team]", "  Duyurular", "  Genel", "  Foundry"]);
        let mut d = sample();
        d.chat_mut("a@g.us").unread = 0;
        let rows = build(&d, "", Filter::Unread, &HashSet::new(), 0);
        assert_eq!(names(&rows), ["[Core Team]", "  Genel", "  Foundry"]);
        let rows = build(&d, "", Filter::Groups, &HashSet::new(), 0);
        assert_eq!(names(&rows), ["[Core Team]"]);
    }

    /// Pinned chats, most recently pinned first.
    #[test]
    fn pinned_order() {
        let mut d = sample();
        d.chat_mut("1@s.whatsapp.net").pinned = 5;
        d.chat_mut("g@g.us").pinned = 9;
        let ids: Vec<&str> = pinned(&d).iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["g@g.us", "1@s.whatsapp.net"]);
    }

    #[test]
    fn archived_chats_only_in_the_archive() {
        let mut d = sample();
        d.chat_mut("2@s.whatsapp.net").archived = true;
        d.chat_mut("f@g.us").archived = true;
        let open = HashSet::from(["c@g.us".to_string()]);
        let rows = build(&d, "", Filter::All, &open, 0);
        assert_eq!(names(&rows), ["[Core Team]", "  Duyurular", "  Genel", "Ayşe"]);
        let rows = build(&d, "", Filter::Archived, &open, 0);
        assert_eq!(names(&rows), ["Annem", "[Core Team]", "  Foundry"]);
        // Search inside the archive only.
        assert_eq!(names(&build(&d, "ayse", Filter::Archived, &open, 0)), Vec::<String>::new());
    }

    #[test]
    fn group_with_unknown_community_stays_a_plain_row() {
        let mut d = Data::default();
        add(&mut d, "g@g.us", "Genel", GroupKind::Subgroup, Some("missing@g.us"), 5, 0);
        let rows = build(&d, "", Filter::All, &HashSet::new(), 0);
        assert_eq!(names(&rows), ["Genel"]);
    }
}
