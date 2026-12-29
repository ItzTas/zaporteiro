use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};

use crate::crypto;
use crate::secret::Secret;

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(super) struct MediaRef {
    pub(super) chat: String,
    pub(super) message_id: String,
}

#[derive(Deserialize, Serialize)]
struct Signed {
    media: MediaRef,
    signature: String,
}

impl MediaRef {
    // GOWA hands over the media of any message whose chat and id are known, so a reference is only
    // good when the router wrote it. The prefix keeps the signature from passing for a webhook's.
    fn signed_text(&self) -> String {
        let media = serde_json::to_string(self).expect("serializing strings cannot fail");
        format!("media:{media}")
    }

    pub(super) fn encode(self, secret: &Secret) -> String {
        let signature = crypto::sign(secret, self.signed_text().as_bytes());
        let signed = Signed {
            media: self,
            signature,
        };
        URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&signed).expect("serializing strings cannot fail"))
    }

    pub(super) fn decode(encoded: &str, secret: &Secret) -> Option<Self> {
        let decoded = URL_SAFE_NO_PAD.decode(encoded).ok()?;
        let Signed { media, signature } = serde_json::from_slice(&decoded).ok()?;
        crypto::verify(secret, media.signed_text().as_bytes(), &signature).then_some(media)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secret(text: &str) -> Secret {
        Secret::new(text.to_owned())
    }

    fn media(message_id: &str) -> MediaRef {
        MediaRef {
            chat: "120363000000000000@g.us".to_owned(),
            message_id: message_id.to_owned(),
        }
    }

    #[test]
    fn a_reference_reads_back_with_the_secret_that_signed_it() {
        let encoded = media("3EB0").encode(&secret("one"));

        assert_eq!(
            MediaRef::decode(&encoded, &secret("one")),
            Some(media("3EB0"))
        );
        assert_eq!(MediaRef::decode(&encoded, &secret("other")), None);
    }

    #[test]
    fn a_reference_to_another_message_needs_its_own_signature() {
        let signed = URL_SAFE_NO_PAD
            .decode(media("3EB0").encode(&secret("one")))
            .unwrap();
        let forged = String::from_utf8(signed).unwrap().replace("3EB0", "3EB1");

        let decoded = MediaRef::decode(&URL_SAFE_NO_PAD.encode(forged), &secret("one"));

        assert_eq!(decoded, None);
    }
}
