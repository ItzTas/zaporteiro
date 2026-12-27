use crate::model::ChatId;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LidPhone {
    pub lid: ChatId,
    pub phone: ChatId,
}

impl LidPhone {
    pub fn new(one: &str, other: &str) -> Option<Self> {
        let is_lid = |id: &str| id.ends_with("@lid");
        let is_phone = |id: &str| id.ends_with("@s.whatsapp.net");
        let (lid, phone) = [(one, other), (other, one)]
            .into_iter()
            .find(|(lid, phone)| is_lid(lid) && is_phone(phone))?;
        Some(Self {
            lid: ChatId(lid.to_owned()),
            phone: ChatId(phone.to_owned()),
        })
    }
}
