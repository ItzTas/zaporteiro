use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Serialize;

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum MediaType {
    Image,
    Video,
    Audio,
    Document,
    Sticker,
}

#[derive(Serialize)]
pub(super) struct MediaRef {
    pub(super) kind: MediaType,
    pub(super) body: DownloadBody,
}

#[derive(Serialize)]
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

impl MediaRef {
    pub(super) fn encode(&self) -> String {
        let encoded =
            serde_json::to_vec(self).expect("serializing strings and numbers cannot fail");
        URL_SAFE_NO_PAD.encode(encoded)
    }
}
