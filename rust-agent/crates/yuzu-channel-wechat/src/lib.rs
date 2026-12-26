pub mod actor;
pub mod inbox;
pub mod meme;
pub mod ocr;
pub mod wechat;
pub mod x11;

pub use actor::{UiActorHandle, UiJob};
pub use inbox::{detect_unread_badges, header_matches_target, normalize_chat_title, FrameDiffer, UnreadBadge};
pub use meme::generate_meme_card;
pub use ocr::{OcrEngine, OcrLine, TesseractOcrEngine};
pub use wechat::{ChatMessage, WeChatChannel, WeChatDriver, WeChatSnapshot, WeChatState};
