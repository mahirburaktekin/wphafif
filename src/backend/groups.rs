//! Group details WhatsApp does not put in messages: community structure,
//! who may write, and profile pictures.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use whatsapp_rust::features::{
    GroupHierarchy, ProfilePictureLookup, ProfilePictureRequest, ProfilePictureTarget, ProfilePictureType,
    SubgroupKind,
};
use whatsapp_rust::prelude::*;
use whatsapp_rust::wacore::net::HttpRequest;
use whatsapp_rust::{AppStateResyncMode, WAPatchName};

use crate::state::Shared;
use crate::store::GroupKind;

/// Pictures fetched after connecting, for the most recent chats. The rest
/// are fetched when opened.
const PICTURES_ON_CONNECT: usize = 120;

/// Groups whose write permission was checked since the app started.
#[derive(Default)]
pub struct Checked(Mutex<HashSet<String>>);

impl Checked {
    /// Returns true the first time it is asked about `id`.
    fn first(&self, id: &str) -> bool {
        self.0.lock().unwrap().insert(id.to_string())
    }

    pub fn forget(&self, id: &str) {
        self.0.lock().unwrap().remove(id);
    }
}

/// After connecting: names and community structure of every group, write
/// permission for announcement groups, then profile pictures.
pub async fn on_connected(s: Arc<Shared>, client: Arc<Client>, checked: Arc<Checked>) {
    load_groups(&s, &client).await;
    load_contacts_once(&s, &client).await;

    let announcements: Vec<String> = {
        let data = s.data.lock().unwrap();
        data.chats.values().filter(|c| c.kind == GroupKind::Announcement).map(|c| c.id.clone()).collect()
    };
    for id in announcements {
        if checked.first(&id) {
            check_write_access(&s, &client, &id).await;
        }
    }

    let recent: Vec<String> = {
        let data = s.data.lock().unwrap();
        let mut chats: Vec<_> =
            data.chats.values().filter(|c| c.visible() || c.kind == GroupKind::Community).collect();
        chats.sort_by_key(|c| std::cmp::Reverse(c.last_ts));
        chats.into_iter().take(PICTURES_ON_CONNECT).map(|c| c.id.clone()).collect()
    };
    for id in recent {
        update_picture(&s, &client, &id).await;
        // Gentle on the server: these are one request each.
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

/// Address book names arrive as app-state records when the device is
/// linked. Sessions linked before the app kept them ask for a replay once;
/// later changes arrive as events by themselves.
async fn load_contacts_once(s: &Arc<Shared>, client: &Arc<Client>) {
    if s.data.lock().unwrap().contacts_synced {
        return;
    }
    let collections = [WAPatchName::CriticalUnblockLow];
    match client.resync_app_state(collections, AppStateResyncMode::Snapshot).await {
        Ok(report) if report.all_synced() => {
            s.data.lock().unwrap().contacts_synced = true;
            s.mark_dirty();
        }
        Ok(_) => log::warn!("contacts only partly synced, will retry on next connect"),
        Err(e) => log::warn!("contact sync failed: {e}"),
    }
}

/// The user opened a chat: make sure its details are current.
pub async fn on_opened(s: Arc<Shared>, client: Arc<Client>, checked: Arc<Checked>, id: String) {
    if id.ends_with("@g.us") && checked.first(&id) {
        check_write_access(&s, &client, &id).await;
    }
    let has_pic = s.data.lock().unwrap().chats.get(&id).is_some_and(|c| c.pic_id.is_some());
    if !has_pic {
        update_picture(&s, &client, &id).await;
    }
}

async fn load_groups(s: &Arc<Shared>, client: &Arc<Client>) {
    let groups = match client.groups().list_participating().await {
        Ok(g) => g,
        Err(e) => {
            log::warn!("group list failed: {e}");
            return;
        }
    };
    {
        let mut data = s.data.lock().unwrap();
        for g in groups {
            let id = g.id.to_non_ad_string();
            let (kind, parent) = match &g.hierarchy {
                GroupHierarchy::Community => (GroupKind::Community, None),
                GroupHierarchy::Subgroup { parent, kind } => {
                    let kind = if *kind == SubgroupKind::Announcement {
                        GroupKind::Announcement
                    } else {
                        GroupKind::Subgroup
                    };
                    (kind, Some(parent.to_non_ad_string()))
                }
                _ => (GroupKind::Plain, None),
            };
            if let Some(parent) = &parent {
                data.chat_mut(parent).kind = GroupKind::Community;
            }
            let subject = g.subject.filter(|n| !n.is_empty());
            if let Some(subject) = &subject {
                data.names.insert(id.clone(), subject.clone());
            }
            let chat = data.chat_mut(&id);
            chat.kind = kind;
            chat.parent = parent;
            if let Some(subject) = subject {
                chat.name = Some(subject);
            }
        }
    }
    s.changed();
}

/// Reads whether only admins may write in a group and whether we are one.
pub async fn check_write_access(s: &Arc<Shared>, client: &Arc<Client>, id: &str) {
    let Ok(jid) = id.parse::<Jid>() else { return };
    let meta = match client.groups().fetch_metadata(&jid).await {
        Ok(m) => m,
        Err(e) => {
            log::warn!("group info for {id} failed: {e}");
            return;
        }
    };
    let device = client.persistence_manager().get_device_snapshot();
    let me = [device.pn.as_ref(), device.lid.as_ref()];
    let is_me = |j: &Jid| me.iter().flatten().any(|m| m.user == j.user);
    let admin = meta.participants.iter().any(|p| {
        p.is_admin()
            && (is_me(&p.jid)
                || p.phone_number.as_ref().is_some_and(is_me)
                || p.lid.as_ref().is_some_and(is_me))
    });
    let read_only = meta.is_announcement && !admin;
    {
        let mut data = s.data.lock().unwrap();
        // Members' phone numbers, so LID-only senders get a name.
        for p in &meta.participants {
            if let (Some(lid), Some(pn)) = (p.lid.as_ref(), p.phone_number.as_ref()) {
                data.lid_to_pn.insert(lid.to_non_ad_string(), pn.to_non_ad_string());
            }
        }
        let Some(chat) = data.chats.get_mut(id) else { return };
        if chat.read_only == read_only {
            return;
        }
        chat.read_only = read_only;
    }
    s.changed();
}

/// Fetches the chat's picture when it changed since the saved one.
pub async fn update_picture(s: &Arc<Shared>, client: &Arc<Client>, id: &str) {
    let Ok(jid) = id.parse::<Jid>() else { return };
    let (kind, known) = {
        let data = s.data.lock().unwrap();
        let Some(c) = data.chats.get(id) else { return };
        (c.kind, c.pic_id.clone())
    };
    let target = match kind {
        GroupKind::Community => ProfilePictureTarget::Community(&jid),
        _ if id.ends_with("@g.us") => ProfilePictureTarget::Group(&jid),
        _ => ProfilePictureTarget::Contact(&jid),
    };
    let request =
        ProfilePictureRequest::new(target, ProfilePictureType::Preview).existing_id(known.as_deref());
    let picture = match client.pictures().lookup(request).await {
        Ok(ProfilePictureLookup::Found(p)) => p,
        Ok(ProfilePictureLookup::Unchanged) => return,
        Ok(_) => return set_picture(s, id, None),
        Err(e) => {
            log::debug!("picture lookup for {id} failed: {e}");
            return;
        }
    };
    let bytes = match client.http_client().execute(HttpRequest::get(picture.url.clone())).await {
        Ok(r) if r.status_code == 200 && !r.body.is_empty() => r.body,
        Ok(r) => {
            log::debug!("picture download for {id}: HTTP {}", r.status_code);
            return;
        }
        Err(e) => {
            log::debug!("picture download for {id} failed: {e}");
            return;
        }
    };
    let path = s.pic_path(id);
    let written = std::fs::create_dir_all(s.pic_dir()).and_then(|_| std::fs::write(&path, bytes));
    match written {
        Ok(()) => set_picture(s, id, Some(picture.id)),
        Err(e) => log::warn!("saving picture failed: {e}"),
    }
}

/// Records which picture is on disk; `None` removes it.
pub fn set_picture(s: &Arc<Shared>, id: &str, pic_id: Option<String>) {
    if pic_id.is_none() {
        let _ = std::fs::remove_file(s.pic_path(id));
    }
    {
        let mut data = s.data.lock().unwrap();
        let Some(chat) = data.chats.get_mut(id) else { return };
        if chat.pic_id == pic_id {
            return;
        }
        chat.pic_id = pic_id;
    }
    s.changed();
}
