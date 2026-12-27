use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use reqwest::Url;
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

impl DownloadBody {
    fn points_at_whatsapp(&self) -> bool {
        let rooted = self.direct_path.starts_with('/') && !self.direct_path.starts_with("//");
        rooted && (self.url.is_empty() || is_whatsapp_url(&self.url))
    }
}

fn is_whatsapp_url(raw: &str) -> bool {
    let Ok(url) = Url::parse(raw) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    let ours = host == "whatsapp.net" || host.ends_with(".whatsapp.net");
    let after_host = raw
        .strip_prefix("https://")
        .and_then(|rest| rest.strip_prefix(host));
    ours && after_host.is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '?']))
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
        let reference: Self = serde_json::from_slice(&decoded).ok()?;
        reference.body.points_at_whatsapp().then_some(reference)
    }

    pub(super) fn encode(&self) -> String {
        let encoded =
            serde_json::to_vec(self).expect("serializing strings and numbers cannot fail");
        URL_SAFE_NO_PAD.encode(encoded)
    }
}
