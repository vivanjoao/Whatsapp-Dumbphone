//! Native protocol boundary. No HTTP types or HTML cross this module.
use crate::domain::{self, Chat, Conversation, Gateway, GatewayError, Message};
use anyhow::Result;
use async_trait::async_trait;
use std::{
    collections::HashMap,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::Mutex;
use whatsapp_rust::store::{SqliteStoreConfig, Synchronous};
use whatsapp_rust::wacore::types::events::{BatchOrigin, InboundMessage, MessageBatch};
use whatsapp_rust::{InboundDurabilityHook, prelude::*};
use whatsapp_rust_chat_store::{ChatCursor, ChatEntry, ChatStore, ContactEntry};

pub struct NativeGateway {
    details: bool,
    group_names: Mutex<GroupNames>,
    client: Arc<Client>,
    history: Arc<ChatStore>,
    healthy: Arc<AtomicBool>,
    connected: Arc<AtomicBool>,
}
#[derive(Default)]
struct GroupNames {
    values: HashMap<String, String>,
    retry_at: Option<Instant>,
}
struct DurableInbox {
    history: Arc<ChatStore>,
    gate: Mutex<()>,
    healthy: Arc<AtomicBool>,
}
#[async_trait]
impl InboundDurabilityHook for DurableInbox {
    async fn on_messages(&self, _client: Arc<Client>, batch: &[InboundMessage]) -> Result<()> {
        self.persist(batch).await
    }
}
impl DurableInbox {
    async fn persist(&self, batch: &[InboundMessage]) -> Result<()> {
        let _guard = self.gate.lock().await;
        // The SDK acknowledges only after every chunk has been durably committed.
        // Replay is safe: chat-store deduplicates its stored message identity.
        for chunk in batch.chunks(128) {
            let event = Event::Messages(
                MessageBatch::builder()
                    .messages(Arc::<[InboundMessage]>::from(chunk))
                    .origin(BatchOrigin::Live)
                    .build(),
            );
            self.history.handler().handle_event(Arc::new(event));
            if let Err(err) = self.history.flush().await {
                self.healthy.store(false, Ordering::Release);
                return Err(err.into());
            }
        }
        Ok(())
    }
}
impl NativeGateway {
    pub async fn open(dir: &Path) -> Result<(Arc<Self>, Bot)> {
        Self::open_with_details(dir, true).await
    }
    pub async fn open_with_details(dir: &Path, details: bool) -> Result<(Arc<Self>, Bot)> {
        let backend = SqliteStore::with_config(
            dir.join("whatsapp.db").to_string_lossy().as_ref(),
            SqliteStoreConfig {
                read_pool_size: 2,
                synchronous: Synchronous::Full,
                busy_timeout: std::time::Duration::from_secs(5),
                ..Default::default()
            },
        )
        .await?;
        let history = ChatStore::new(&backend).await?;
        history.skip_hook_committed_batches(true);
        let healthy = Arc::new(AtomicBool::new(true));
        let connected = Arc::new(AtomicBool::new(false));
        let event_connected = connected.clone();
        let event_history = history.clone();
        let event_health = healthy.clone();
        let bot = Bot::builder().with_backend(backend)
            .with_http_client(crate::http_client::new())
            .with_event_delivery(whatsapp_rust::bot::EventDelivery::Ordered { capacity: 128 })
            .with_inbound_durability_hook(DurableInbox { history: history.clone(), gate: Mutex::new(()), healthy: healthy.clone() })
            .on_qr_code(|payload, _| async move {
                if let Ok(code) = qrcode::QrCode::new(payload.as_bytes()) {
                    eprintln!("Pair using the smartphone's Linked Devices menu (administrative terminal only):\n{}",code.render::<qrcode::render::unicode::Dense1x2>().build());
                }
            })
            .on_event(move |event, _| {
                let history = event_history.clone();
                let healthy = event_health.clone();
                let connected = event_connected.clone();
                async move {
                    match event.as_ref() {
                        Event::Connected(_) => connected.store(true, Ordering::Release),
                        Event::Disconnected(_) | Event::LoggedOut(_) => connected.store(false, Ordering::Release),
                        _ => {},
                    }
                    history.handler().handle_event(event);
                    if history.flush().await.is_err() { healthy.store(false,Ordering::Release); }
                }
            }).build().await?;
        let gateway = Arc::new(Self {
            details,
            group_names: Mutex::new(GroupNames::default()),
            client: bot.client(),
            history,
            healthy,
            connected,
        });
        Ok((gateway, bot))
    }
    async fn contact_label(&self, id: &str, fallback: &str) -> Result<String, GatewayError> {
        let jid = Self::jid(id)?;
        if id.ends_with("@g.us") {
            let mut names = self.group_names.lock().await;
            if names
                .retry_at
                .is_none_or(|deadline| Instant::now() >= deadline)
            {
                names.retry_at = Some(Instant::now() + Duration::from_secs(30));
                if let Ok(Ok(groups)) = tokio::time::timeout(
                    Duration::from_secs(3),
                    self.client.groups().get_participating(),
                )
                .await
                {
                    names.values = groups
                        .into_iter()
                        .filter_map(|(id, group)| {
                            clean_name(&group.subject).map(|name| (id.to_string(), name.to_owned()))
                        })
                        .take(4096)
                        .collect();
                    names.retry_at = Some(Instant::now() + Duration::from_secs(300));
                }
            }
            return Ok(group_label(
                id,
                names.values.get(id).map(String::as_str),
                fallback,
            ));
        }
        let mapping = failed(self.client.get_lid_pn_entry(&jid).await)?;
        let alternate = mapping.as_ref().map(|entry| {
            if jid.is_pn() {
                format!("{}@lid", entry.lid)
            } else {
                format!("{}@s.whatsapp.net", entry.phone_number)
            }
        });
        let (contact, alias) = contact_entries(&self.history, &jid, alternate.as_deref()).await?;
        let number = if jid.is_pn() {
            Some(jid.user.to_string())
        } else {
            mapping.map(|entry| entry.phone_number.to_string())
        };
        Ok(person_label(
            contact.as_ref(),
            alias.as_ref(),
            number.as_deref(),
            fallback,
            self.details,
        ))
    }
    pub async fn flush(&self) -> Result<()> {
        self.history.flush().await?;
        Ok(())
    }
    fn jid(id: &str) -> Result<Jid, GatewayError> {
        if !domain::valid_id(id) {
            return Err(GatewayError::NotFound);
        }
        id.replace("@c.us", "@s.whatsapp.net")
            .parse()
            .map_err(|_| GatewayError::NotFound)
    }
}
fn failed<T>(result: Result<T, impl std::fmt::Display>) -> Result<T, GatewayError> {
    result.map_err(|_| GatewayError::Failed)
}
#[async_trait]
impl Gateway for NativeGateway {
    fn ready(&self) -> bool {
        self.healthy.load(Ordering::Acquire)
            && self.connected.load(Ordering::Acquire)
            && self.client.is_connected()
            && self.client.is_logged_in()
            && self.client.stats().events_dropped == 0
    }
    async fn chats(&self) -> Result<Vec<Chat>, GatewayError> {
        let mut chats = stored_chats(&self.history).await?;
        for chat in &mut chats {
            chat.name = self.contact_label(&chat.id, &chat.name).await?;
        }
        Ok(chats)
    }
    async fn conversation(&self, id: &str) -> Result<Conversation, GatewayError> {
        let mut conversation = stored_conversation(&self.history, id).await?;
        conversation.chat.name = self
            .contact_label(&conversation.chat.id, &conversation.chat.name)
            .await?;
        for message in &mut conversation.messages {
            message.sender_name = self
                .contact_label(&message.sender_id, &message.sender_name)
                .await?;
        }
        Ok(conversation)
    }
    async fn mark_read(&self, conversation: &Conversation) -> Result<(), GatewayError> {
        let jid = Self::jid(&conversation.chat.id)?;
        for msg in conversation.messages.iter().filter(|m| !m.from_me) {
            let sender = Self::jid(&msg.sender_id)?;
            failed(
                self.client
                    .mark_as_read(&jid, Some(&sender), &[&msg.id])
                    .await,
            )?;
        }
        failed(
            self.client
                .chat_actions()
                .mark_chat_as_read(&jid, true, None)
                .await,
        )?;
        Ok(())
    }
    async fn media(
        &self,
        id: &str,
        message: &str,
        kind: domain::MediaKind,
    ) -> Result<domain::Media, GatewayError> {
        let jid = Self::jid(id)?;
        let row =
            failed(self.history.message(&jid, message).await)?.ok_or(GatewayError::NotFound)?;
        if row.revoked {
            return Err(GatewayError::NotFound);
        }
        let proto = row.message.ok_or(GatewayError::NotFound)?;
        if proto.is_view_once() {
            return Err(GatewayError::NotFound);
        }
        let proto = proto.get_base_message();
        let length = match kind {
            domain::MediaKind::Image => proto.image_message.as_option().and_then(|m| m.file_length),
            domain::MediaKind::Audio => proto.audio_message.as_option().and_then(|m| m.file_length),
        };
        if length.is_some_and(|len| len > domain::MEDIA_MAX as u64) {
            return Err(GatewayError::Failed);
        }
        // View-once messages are deliberately not unwrapped for persistent access.
        let downloadable: &dyn whatsapp_rust::wacore::download::Downloadable = match kind {
            domain::MediaKind::Image => proto
                .image_message
                .as_option()
                .ok_or(GatewayError::NotFound)?,
            domain::MediaKind::Audio => proto
                .audio_message
                .as_option()
                .ok_or(GatewayError::NotFound)?,
        };
        let data = failed(
            self.client
                .download_to_writer(downloadable, LimitedMedia(std::io::Cursor::new(Vec::new())))
                .await,
        )?
        .0
        .into_inner();
        let mime = kind.mime(&data).ok_or(GatewayError::Failed)?;
        Ok(domain::Media { bytes: data, mime })
    }
    async fn send_media(
        &self,
        id: &str,
        kind: domain::MediaKind,
        bytes: Vec<u8>,
    ) -> Result<(), GatewayError> {
        if !self.ready() {
            return Err(GatewayError::Unavailable);
        }
        if bytes.is_empty() || bytes.len() > domain::MEDIA_MAX {
            return Err(GatewayError::Failed);
        }
        let mime = kind.mime(&bytes).ok_or(GatewayError::Failed)?;
        let jid = Self::jid(id)?;
        let media_type = match kind {
            domain::MediaKind::Image => whatsapp_rust::wacore::download::MediaType::Image,
            domain::MediaKind::Audio => whatsapp_rust::wacore::download::MediaType::Audio,
        };
        let upload = failed(
            self.client
                .upload(bytes, media_type, whatsapp_rust::UploadOptions::default())
                .await,
        )?;
        let mut message = wa::Message::default();
        match kind {
            domain::MediaKind::Image => {
                message.image_message = MessageField::some(wa::message::ImageMessage {
                    url: Some(upload.url),
                    direct_path: Some(upload.direct_path),
                    media_key: Some(upload.media_key.to_vec()),
                    file_sha256: Some(upload.file_sha256.to_vec()),
                    file_enc_sha256: Some(upload.file_enc_sha256.to_vec()),
                    file_length: Some(upload.file_length),
                    mimetype: Some(mime.into()),
                    ..Default::default()
                })
            }
            domain::MediaKind::Audio => {
                message.audio_message = MessageField::some(wa::message::AudioMessage {
                    url: Some(upload.url),
                    direct_path: Some(upload.direct_path),
                    media_key: Some(upload.media_key.to_vec()),
                    file_sha256: Some(upload.file_sha256.to_vec()),
                    file_enc_sha256: Some(upload.file_enc_sha256.to_vec()),
                    file_length: Some(upload.file_length),
                    mimetype: Some(mime.into()),
                    ptt: Some(false),
                    ..Default::default()
                })
            }
        }
        let sent = failed(self.client.send_message(jid.clone(), message.clone()).await)?;
        failed(
            self.history
                .record_outgoing(&jid, sent.message_id, &message, chrono::Utc::now()),
        )?;
        failed(self.history.flush().await)
    }
    async fn send(&self, id: &str, text: &str) -> Result<(), GatewayError> {
        if !self.ready() {
            return Err(GatewayError::Unavailable);
        }
        let jid = Self::jid(id)?;
        let message = wa::Message::text(text);
        let sent = failed(self.client.send_message(jid.clone(), message.clone()).await)?;
        failed(
            self.history
                .record_outgoing(&jid, sent.message_id, &message, chrono::Utc::now()),
        )?;
        failed(self.history.flush().await)?;
        Ok(())
    }
}

// Keep each query and the result bounded while walking past unsupported chat
// types. A fixed scan cap could hide every supported conversation behind channels.
async fn stored_chats(history: &ChatStore) -> Result<Vec<Chat>, GatewayError> {
    let mut chats = Vec::with_capacity(domain::CHAT_LIMIT);
    let mut after = None;
    loop {
        let rows = failed(
            history
                .chats_page(true, after, domain::CHAT_LIMIT as i64)
                .await,
        )?;
        let exhausted = rows.len() < domain::CHAT_LIMIT;
        after = rows.last().map(ChatCursor::from);
        for row in rows {
            let id = row.jid.to_string();
            if !domain::valid_id(&id) {
                continue;
            }
            chats.push(Chat {
                id,
                name: chat_name(history, &row).await?,
                unread: row.unread_count,
            });
            if chats.len() == domain::CHAT_LIMIT {
                return Ok(chats);
            }
        }
        if exhausted {
            return Ok(chats);
        }
    }
}

fn clean_name(value: &str) -> Option<&str> {
    let value = value.trim();
    (!value.is_empty() && !domain::valid_id(value)).then_some(value)
}
fn group_label(id: &str, fetched: Option<&str>, fallback: &str) -> String {
    fetched
        .and_then(clean_name)
        .or_else(|| clean_name(fallback))
        .map(str::to_owned)
        .unwrap_or_else(|| format!("Group {}", id.split('@').next().unwrap_or(id)))
}
async fn contact_entries(
    history: &ChatStore,
    jid: &Jid,
    alternate: Option<&str>,
) -> Result<(Option<ContactEntry>, Option<ContactEntry>), GatewayError> {
    let primary = failed(history.contact(jid).await)?;
    let alias = match alternate {
        Some(id) => failed(history.contact(&NativeGateway::jid(id)?).await)?,
        None => None,
    };
    Ok((primary, alias))
}
fn saved_name<'a>(contacts: &[Option<&'a ContactEntry>]) -> Option<&'a str> {
    contacts
        .iter()
        .flatten()
        .filter_map(|c| c.full_name.as_deref().and_then(clean_name))
        .next()
        .or_else(|| {
            contacts
                .iter()
                .flatten()
                .filter_map(|c| c.first_name.as_deref().and_then(clean_name))
                .next()
        })
}
fn person_label(
    primary: Option<&ContactEntry>,
    alias: Option<&ContactEntry>,
    number: Option<&str>,
    fallback: &str,
    details: bool,
) -> String {
    let contacts = [primary, alias];
    if let Some(name) = saved_name(&contacts) {
        return name.to_owned();
    }
    let name = contacts
        .iter()
        .flatten()
        .flat_map(|c| [&c.push_name, &c.business_name])
        .filter_map(|n| n.as_deref().and_then(clean_name))
        .next()
        .or_else(|| clean_name(fallback));
    match (name, number, details) {
        (Some(name), Some(number), true) => format!("{name} (+{number})"),
        (Some(name), _, _) => name.to_owned(),
        (None, Some(number), _) => format!("+{number}"),
        _ => "Unknown contact (number unavailable)".to_owned(),
    }
}
async fn chat_name(history: &ChatStore, chat: &ChatEntry) -> Result<String, GatewayError> {
    let id = chat.jid.to_string();
    if id.ends_with("@g.us") {
        return Ok(group_label(
            &id,
            None,
            chat.name.as_deref().unwrap_or_default(),
        ));
    }
    let contact = failed(history.contact(&chat.jid).await)?;
    Ok(saved_name(&[contact.as_ref()])
        .or_else(|| {
            contact.as_ref().and_then(|c| {
                [&c.push_name, &c.business_name]
                    .into_iter()
                    .filter_map(|n| n.as_deref().and_then(clean_name))
                    .next()
            })
        })
        .or_else(|| chat.name.as_deref().and_then(clean_name))
        .map(str::to_owned)
        .unwrap_or(id))
}

async fn stored_conversation(history: &ChatStore, id: &str) -> Result<Conversation, GatewayError> {
    let jid = NativeGateway::jid(id)?;
    let c = failed(history.chat(&jid).await)?.ok_or(GatewayError::NotFound)?;
    let mut rows = failed(
        history
            .messages(&jid, None, domain::MESSAGE_LIMIT as i64)
            .await,
    )?;
    rows.reverse();
    let mut messages = Vec::with_capacity(rows.len());
    for row in rows {
        let contact = failed(history.contact(&row.sender_jid).await)?;
        let name = contact
            .as_ref()
            .and_then(|c| c.display_name())
            .map(str::to_owned)
            .unwrap_or_else(|| row.sender_jid.to_string());
        let kind = row.kind.as_str();
        messages.push(Message {
            id: row.id,
            sender_id: row.sender_jid.to_string(),
            sender_name: name,
            text: if row.revoked {
                "[Message removed]".into()
            } else {
                row.text
                    .unwrap_or_default()
                    .chars()
                    .take(domain::MESSAGE_MAX)
                    .collect()
            },
            from_me: row.from_me,
            time: row.timestamp.format("%H:%M").to_string(),
            media: (!row.revoked && kind != "text").then(|| kind.to_owned()),
        });
    }
    Ok(Conversation {
        chat: Chat {
            id: c.jid.to_string(),
            name: chat_name(history, &c).await?,
            unread: c.unread_count,
        },
        messages,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use whatsapp_rust::wacore::types::message::{MessageInfo, MessageSource};
    fn contact(id: &str, saved: Option<&str>, profile: Option<&str>) -> ContactEntry {
        ContactEntry {
            jid: id.parse().unwrap(),
            full_name: saved.map(str::to_owned),
            first_name: None,
            push_name: profile.map(str::to_owned),
            business_name: None,
        }
    }
    #[test]
    fn contact_names_prefer_saved_alias_and_filter_identifiers() {
        let primary = contact("456@lid", None, Some("Profile"));
        let alias = contact("123@s.whatsapp.net", Some("Saved name"), None);
        for details in [false, true] {
            assert_eq!(
                person_label(
                    Some(&primary),
                    Some(&alias),
                    Some("123"),
                    "Old history name",
                    details
                ),
                "Saved name"
            );
        }
        assert_eq!(
            person_label(Some(&primary), None, Some("123"), "Old", true),
            "Profile (+123)"
        );
        assert_eq!(
            person_label(Some(&primary), None, Some("123"), "Old", false),
            "Profile"
        );
        assert_eq!(
            person_label(None, None, None, "456@lid", true),
            "Unknown contact (number unavailable)"
        );
        assert_eq!(
            person_label(None, None, Some("123"), "123@s.whatsapp.net", true),
            "+123"
        );
    }
    #[test]
    fn groups_prefer_metadata_and_never_display_email_like_ids() {
        assert_eq!(
            group_label("123@g.us", Some("New group"), "Old group"),
            "New group"
        );
        assert_eq!(group_label("123@g.us", None, "Old group"), "Old group");
        assert_eq!(group_label("123@g.us", None, "123@g.us"), "Group 123");
        assert_eq!(group_label("123@g.us", Some("  "), ""), "Group 123");
    }
    #[tokio::test]
    async fn stored_contacts_are_resolved_in_both_alias_directions() {
        let dir = tempfile::tempdir().unwrap();
        let backend = SqliteStore::new(dir.path().join("aliases.db").to_str().unwrap())
            .await
            .unwrap();
        let history = ChatStore::new(&backend).await.unwrap();
        let inbox = DurableInbox {
            history: history.clone(),
            gate: Mutex::new(()),
            healthy: Arc::new(AtomicBool::new(true)),
        };
        inbox
            .persist(&[
                incoming("123@s.whatsapp.net", "Phone name", 1700000000),
                incoming("456@lid", "Lid name", 1700000001),
            ])
            .await
            .unwrap();
        let (pn, lid) = contact_entries(
            &history,
            &"123@s.whatsapp.net".parse().unwrap(),
            Some("456@lid"),
        )
        .await
        .unwrap();
        assert_eq!(pn.unwrap().push_name.as_deref(), Some("Phone name"));
        assert_eq!(lid.unwrap().push_name.as_deref(), Some("Lid name"));
        let (lid, pn) = contact_entries(
            &history,
            &"456@lid".parse().unwrap(),
            Some("123@s.whatsapp.net"),
        )
        .await
        .unwrap();
        assert_eq!(pn.unwrap().push_name.as_deref(), Some("Phone name"));
        assert_eq!(lid.unwrap().push_name.as_deref(), Some("Lid name"));
    }
    fn incoming(id: &str, push_name: &str, timestamp: i64) -> InboundMessage {
        let jid: Jid = id.parse().unwrap();
        InboundMessage::builder()
            .message(Arc::new(wa::Message::text("Offline fixture")))
            .info(Arc::new(MessageInfo {
                id: format!("fixture-{id}"),
                push_name: push_name.into(),
                timestamp: chrono::DateTime::from_timestamp(timestamp, 0).unwrap(),
                source: MessageSource {
                    chat: jid.clone(),
                    sender: jid,
                    is_group: id.ends_with("@g.us"),
                    ..Default::default()
                },
                ..Default::default()
            }))
            .build()
    }

    #[tokio::test]
    async fn stored_chat_names_resolve_contacts_in_list_and_header() {
        use diesel::RunQueryDsl;
        let dir = tempfile::tempdir().unwrap();
        let backend = SqliteStore::new(dir.path().join("names.db").to_str().unwrap())
            .await
            .unwrap();
        let history = ChatStore::new(&backend).await.unwrap();
        let inbox = DurableInbox {
            history: history.clone(),
            gate: Mutex::new(()),
            healthy: Arc::new(AtomicBool::new(true)),
        };
        inbox
            .persist(&[
                incoming("123@s.whatsapp.net", "Alice Known", 1_700_000_000),
                incoming("124@s.whatsapp.net", "Bob Known", 1_700_000_001),
                incoming("125@s.whatsapp.net", "", 1_700_000_002),
                incoming("126-1@g.us", "Group Sender", 1_700_000_003),
            ])
            .await
            .unwrap();
        let alice: Jid = "123@s.whatsapp.net".parse().unwrap();
        assert!(history.chat(&alice).await.unwrap().unwrap().name.is_none());
        assert_eq!(
            history
                .contact(&alice)
                .await
                .unwrap()
                .unwrap()
                .display_name(),
            Some("Alice Known")
        );
        // Stored history-sync names can be blank; set them without a network fixture.
        backend
            .shared()
            .run(|conn| {
                diesel::sql_query("UPDATE chats SET name = '   ' WHERE jid = '124@s.whatsapp.net'")
                    .execute(conn)
                    .map_err(|e| {
                        whatsapp_rust::wacore::store::error::StoreError::Database(Box::new(e))
                    })?;
                diesel::sql_query("UPDATE chats SET name = 'Group Title' WHERE jid = '126-1@g.us'")
                    .execute(conn)
                    .map_err(|e| {
                        whatsapp_rust::wacore::store::error::StoreError::Database(Box::new(e))
                    })?;
                Ok(())
            })
            .await
            .unwrap();
        let chats = stored_chats(&history).await.unwrap();
        for (id, expected) in [
            ("123@s.whatsapp.net", "Alice Known"),
            ("124@s.whatsapp.net", "Bob Known"),
            ("125@s.whatsapp.net", "125@s.whatsapp.net"),
            ("126-1@g.us", "Group Title"),
        ] {
            assert_eq!(
                chats.iter().find(|chat| chat.id == id).unwrap().name,
                expected
            );
            let conversation = stored_conversation(&history, id).await.unwrap();
            assert_eq!(conversation.chat.name, expected);
            assert_eq!(conversation.messages.len(), 1);
            assert_eq!(conversation.messages[0].text, "Offline fixture");
        }
    }

    #[tokio::test]
    async fn stored_chat_list_pages_past_unsupported_types_to_fill_limit() {
        let dir = tempfile::tempdir().unwrap();
        let backend = SqliteStore::new(dir.path().join("types.db").to_str().unwrap())
            .await
            .unwrap();
        let history = ChatStore::new(&backend).await.unwrap();
        let inbox = DurableInbox {
            history: history.clone(),
            gate: Mutex::new(()),
            healthy: Arc::new(AtomicBool::new(true)),
        };
        let mut items: Vec<_> = (100..165)
            .map(|n| incoming(&format!("{n}@newsletter"), "Channel", 1_700_001_000))
            .collect();
        items.push(incoming("status@broadcast", "Status", 1_700_001_000));
        inbox.persist(&items).await.unwrap();
        assert!(stored_chats(&history).await.unwrap().is_empty());
        let supported = (200..222)
            .map(|n| {
                let suffix = match n % 3 {
                    0 => "g.us",
                    1 => "lid",
                    _ => "s.whatsapp.net",
                };
                incoming(&format!("{n}@{suffix}"), "Supported", 1_700_000_000 + n)
            })
            .collect::<Vec<_>>();
        inbox.persist(&supported).await.unwrap();
        let raw = history
            .chats(true, domain::CHAT_LIMIT as i64)
            .await
            .unwrap();
        assert!(
            raw.iter()
                .all(|chat| !domain::valid_id(&chat.jid.to_string()))
        );
        let chats = stored_chats(&history).await.unwrap();
        assert_eq!(chats.len(), domain::CHAT_LIMIT);
        assert!(chats.iter().all(|chat| domain::valid_id(&chat.id)));
        let expected: Vec<_> = supported
            .iter()
            .rev()
            .take(domain::CHAT_LIMIT)
            .map(|item| item.info.source.chat.to_string())
            .collect();
        assert_eq!(
            chats.iter().map(|chat| chat.id.clone()).collect::<Vec<_>>(),
            expected
        );
        for chat in chats {
            assert_eq!(
                stored_conversation(&history, &chat.id)
                    .await
                    .unwrap()
                    .messages
                    .len(),
                1
            );
        }
        assert!(matches!(
            stored_conversation(&history, "100@newsletter").await,
            Err(GatewayError::NotFound)
        ));
        assert!(matches!(
            stored_conversation(&history, "status@broadcast").await,
            Err(GatewayError::NotFound)
        ));
    }

    #[tokio::test]
    async fn native_store_materializes_duplicate_inbound_messages_once() {
        let dir = tempfile::tempdir().unwrap();
        let backend = SqliteStore::new(dir.path().join("test.db").to_str().unwrap())
            .await
            .unwrap();
        let history = ChatStore::new(&backend).await.unwrap();
        let inbox = DurableInbox {
            history: history.clone(),
            gate: Mutex::new(()),
            healthy: Arc::new(AtomicBool::new(true)),
        };
        let jid: Jid = "123@s.whatsapp.net".parse().unwrap();
        let item = InboundMessage::builder()
            .message(Arc::new(wa::Message::text("Olá native")))
            .info(Arc::new(MessageInfo {
                id: "test-id".into(),
                push_name: "Contact".into(),
                timestamp: chrono::Utc::now(),
                source: MessageSource {
                    chat: jid.clone(),
                    sender: jid.clone(),
                    ..Default::default()
                },
                ..Default::default()
            }))
            .build();
        inbox.persist(&[item.clone(), item.clone()]).await.unwrap();
        inbox.persist(&[item]).await.unwrap();
        let messages = history.messages(&jid, None, 10).await.unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].text.as_deref(), Some("Olá native"));
        let chats = history.chats(true, 20).await.unwrap();
        assert_eq!(chats.len(), 1);
        assert_eq!(chats[0].unread_count, 1);
        // A separately opened query view sees the durable commit, not a cache.
        let second = ChatStore::new(&backend).await.unwrap();
        assert_eq!(second.messages(&jid, None, 10).await.unwrap().len(), 1);
    }
}

// Bound plaintext growth even when a peer advertises a misleading file length.
struct LimitedMedia(std::io::Cursor<Vec<u8>>);
impl std::io::Write for LimitedMedia {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.0.position().saturating_add(bytes.len() as u64) > domain::MEDIA_MAX as u64 {
            return Err(std::io::Error::other("Media exceeds 8 MiB"));
        }
        std::io::Write::write(&mut self.0, bytes)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
impl std::io::Seek for LimitedMedia {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        std::io::Seek::seek(&mut self.0, pos)
    }
}
impl whatsapp_rust::wacore::download::DownloadWriter for LimitedMedia {
    fn truncate(&mut self, len: u64) -> std::io::Result<()> {
        self.0.get_mut().truncate(len as usize);
        Ok(())
    }
}

#[cfg(test)]
mod media_limit_tests {
    use super::*;
    use std::io::{Seek, SeekFrom, Write};
    #[test]
    fn download_writer_rejects_growth_past_limit() {
        let mut writer = LimitedMedia(std::io::Cursor::new(Vec::new()));
        writer
            .seek(SeekFrom::Start(domain::MEDIA_MAX as u64))
            .unwrap();
        assert!(writer.write_all(b"x").is_err());
        assert!(writer.0.get_ref().is_empty());
    }
}
