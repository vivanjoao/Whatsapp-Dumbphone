use async_trait::async_trait;

pub const MEDIA_MAX: usize = 8 * 1024 * 1024;
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MediaKind {
    Audio,
    Image,
}
impl MediaKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Audio => "audio",
            Self::Image => "image",
        }
    }
    pub fn mime(self, bytes: &[u8]) -> Option<&'static str> {
        match self {
            Self::Image if bytes.starts_with(&[0xff, 0xd8, 0xff]) => Some("image/jpeg"),
            Self::Image if bytes.starts_with(b"\x89PNG\r\n\x1a\n") => Some("image/png"),
            Self::Audio if bytes.starts_with(b"OggS") => Some("audio/ogg"),
            Self::Audio
                if bytes.starts_with(b"ID3")
                    || (bytes.len() > 1
                        && bytes[0] == 0xff
                        && bytes[1] & 0xe0 == 0xe0
                        && bytes[1] & 0x06 != 0) =>
            {
                Some("audio/mpeg")
            }
            Self::Audio if bytes.starts_with(b"#!AMR\n") => Some("audio/amr"),
            Self::Audio
                if bytes.len() > 12 && &bytes[4..8] == b"ftyp" && &bytes[8..12] == b"M4A " =>
            {
                Some("audio/mp4")
            }
            _ => None,
        }
    }
}
pub struct Media {
    pub bytes: Vec<u8>,
    pub mime: &'static str,
}
pub const CHAT_LIMIT: usize = 20;
pub const MESSAGE_LIMIT: usize = 10;
pub const MESSAGE_MAX: usize = 4096;
#[derive(Clone, Debug)]
pub struct Chat {
    pub id: String,
    pub name: String,
    pub unread: i32,
}
#[derive(Clone, Debug)]
pub struct Message {
    pub id: String,
    pub sender_id: String,
    pub sender_name: String,
    pub text: String,
    pub from_me: bool,
    pub time: String,
    pub media: Option<String>,
}
#[derive(Clone, Debug)]
pub struct Conversation {
    pub chat: Chat,
    pub messages: Vec<Message>,
}
#[derive(Debug, Clone, Copy)]
pub enum GatewayError {
    Unavailable,
    NotFound,
    Failed,
}
#[async_trait]
pub trait Gateway: Send + Sync {
    fn ready(&self) -> bool;
    async fn media(
        &self,
        _chat: &str,
        _message: &str,
        _kind: MediaKind,
    ) -> Result<Media, GatewayError> {
        Err(GatewayError::NotFound)
    }
    async fn send_media(
        &self,
        _chat: &str,
        _kind: MediaKind,
        _bytes: Vec<u8>,
    ) -> Result<(), GatewayError> {
        Err(GatewayError::Failed)
    }

    async fn chats(&self) -> Result<Vec<Chat>, GatewayError>;
    async fn conversation(&self, id: &str) -> Result<Conversation, GatewayError>;
    async fn mark_read(&self, conversation: &Conversation) -> Result<(), GatewayError>;
    async fn send(&self, id: &str, text: &str) -> Result<(), GatewayError>;
}
pub fn valid_id(id: &str) -> bool {
    if id.len() > 80 {
        return false;
    }
    let Some((user, server)) = id.split_once('@') else {
        return false;
    };
    matches!(server, "s.whatsapp.net" | "c.us" | "g.us" | "lid")
        && !user.is_empty()
        && user.split('-').count() <= 2
        && user
            .split('-')
            .all(|p| !p.is_empty() && p.len() <= 20 && p.bytes().all(|b| b.is_ascii_digit()))
}
pub fn valid_text(text: &str) -> bool {
    !text.trim().is_empty() && text.chars().count() <= MESSAGE_MAX
}

#[cfg(test)]
mod media_tests {
    use super::*;
    #[test]
    fn formats_are_separate_and_html_is_rejected() {
        assert_eq!(
            MediaKind::Image.mime(b"\xff\xd8\xfffixture"),
            Some("image/jpeg")
        );
        assert_eq!(
            MediaKind::Image.mime(b"\x89PNG\r\n\x1a\nfixture"),
            Some("image/png")
        );
        assert_eq!(MediaKind::Audio.mime(b"OggSfixture"), Some("audio/ogg"));
        assert_eq!(MediaKind::Audio.mime(b"ID3fixture"), Some("audio/mpeg"));
        assert_eq!(MediaKind::Image.mime(b"ID3fixture"), None);
        for kind in [MediaKind::Image, MediaKind::Audio] {
            assert_eq!(kind.mime(b"<svg onload='alert(1)'>"), None);
        }
    }
}
