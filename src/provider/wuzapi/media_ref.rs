use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum MediaType {
    Image,
    Video,
    Audio,
    Document,
    Sticker,
}

#[derive(Deserialize, Serialize)]
pub(super) struct MediaRef {
    pub(super) kind: MediaType,
    pub(super) body: DownloadBody,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct DownloadBody {
    pub(super) url: String,
    pub(super) direct_path: String,
    pub(super) media_key: String,
    pub(super) mimetype: String,
    #[serde(rename = "FileEncSHA256")]
    pub(super) file_enc_sha256: String,
    #[serde(rename = "FileSHA256")]
    pub(super) file_sha256: String,
    pub(super) file_length: u64,
}

impl MediaType {
    pub(super) fn download_route(self) -> &'static str {
        match self {
            MediaType::Image => "downloadimage",
            MediaType::Video => "downloadvideo",
            MediaType::Audio => "downloadaudio",
            MediaType::Document => "downloaddocument",
            MediaType::Sticker => "downloadsticker",
        }
    }
}

impl MediaRef {
    pub(super) fn decode(encoded: &str) -> Option<Self> {
        let decoded = URL_SAFE_NO_PAD.decode(encoded).ok()?;
        serde_json::from_slice(&decoded).ok()
    }

    pub(super) fn encode(&self) -> String {
        let encoded =
            serde_json::to_vec(self).expect("serializing strings and numbers cannot fail");
        URL_SAFE_NO_PAD.encode(encoded)
    }
}
