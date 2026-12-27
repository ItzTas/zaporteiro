use std::collections::{BTreeSet, HashMap};

use crate::identity::{LidMap, is_lid, is_phone};
use crate::model::{Account, ChatId, ChatKind};
use crate::provider::{AnyProvider, Provider};

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Typed {
    Id(ChatId),
    Number(String),
}

#[derive(Default)]
pub(super) struct Note {
    pub(super) numbers: Vec<String>,
    pub(super) notices: Vec<String>,
}

pub(super) struct Resolved {
    ids: HashMap<String, Option<ChatId>>,
    unchecked: Vec<String>,
}

pub(super) fn typed(text: &str) -> Option<Typed> {
    if text.contains('@') {
        let id = ChatId(text.to_owned());
        return id.is_canonical().then_some(Typed::Id(id));
    }
    let punctuation = |letter| matches!(letter, '+' | ' ' | '-' | '(' | ')');
    if !text
        .chars()
        .all(|letter| letter.is_ascii_digit() || punctuation(letter))
    {
        return None;
    }
    let digits: String = text.chars().filter(char::is_ascii_digit).collect();
    (8..=15)
        .contains(&digits.len())
        .then_some(Typed::Number(digits))
}

pub(super) fn person(text: &str) -> Option<Typed> {
    typed(text).filter(|typed| match typed {
        Typed::Id(id) => id.is_person(),
        Typed::Number(_) => true,
    })
}

pub(super) async fn resolve(
    provider: &AnyProvider,
    account: &Account,
    numbers: BTreeSet<String>,
) -> Resolved {
    let numbers = Vec::from_iter(numbers);
    if numbers.is_empty() {
        return Resolved {
            ids: HashMap::new(),
            unchecked: Vec::new(),
        };
    }
    match provider.find_people(account, &numbers).await {
        Ok(found) => Resolved {
            ids: numbers.into_iter().zip(found).collect(),
            unchecked: Vec::new(),
        },
        Err(error) => {
            tracing::warn!(account = %account.id.0, %error, "could not check phone numbers");
            Resolved {
                ids: numbers.iter().map(|number| assumed(number)).collect(),
                unchecked: numbers,
            }
        }
    }
}

fn assumed(number: &str) -> (String, Option<ChatId>) {
    let id = ChatId(format!("{number}@s.whatsapp.net"));
    (number.to_owned(), Some(id))
}

impl Resolved {
    pub(super) fn id(&self, typed: &Typed) -> Result<ChatId, String> {
        match typed {
            Typed::Id(id) => Ok(id.clone()),
            Typed::Number(number) => self
                .ids
                .get(number)
                .cloned()
                .flatten()
                .ok_or_else(|| format!("+{number}")),
        }
    }

    pub(super) fn into_unchecked(self) -> Vec<String> {
        self.unchecked
            .into_iter()
            .map(|number| format!("+{number}"))
            .collect()
    }
}

pub(super) fn shown(id: &ChatId, lids: &LidMap) -> String {
    let phone = lids.phone_of(id).unwrap_or(id);
    match phone.0.strip_suffix("@s.whatsapp.net") {
        Some(digits) => format!("+{digits}"),
        None => id.0.clone(),
    }
}

pub(super) fn unchecked_notice(numbers: &[String]) -> Option<String> {
    let (them, number) = match numbers.len() {
        0 => return None,
        1 => ("it", "number"),
        _ => ("them", "numbers"),
    };
    Some(format!(
        "{} could not be checked with WhatsApp, so this route may not match {them}. Type the \
         {number} again later to check {them}.",
        numbers.join(", ")
    ))
}

pub(super) fn unchecked_grant_notice(numbers: &[String]) -> Option<String> {
    let number = numbers.first()?;
    Some(format!(
        "{number} could not be checked with WhatsApp, so this grant may not match that person. \
         Remove the grant and add the number again later."
    ))
}

#[derive(Clone, Copy, PartialEq)]
enum Missing {
    Lid,
    Number,
}

fn missing(id: &ChatId, lids: &LidMap) -> Option<Missing> {
    if is_phone(&id.0) && lids.lid_of(id).is_none() {
        return Some(Missing::Lid);
    }
    (is_lid(&id.0) && lids.phone_of(id).is_none()).then_some(Missing::Number)
}

pub(super) fn notes(field: &str, lids: &LidMap, list: List) -> Note {
    let people: Vec<ChatId> = field
        .lines()
        .map(str::trim)
        .map(|line| ChatId(line.to_owned()))
        .filter(|id| id.kind() == ChatKind::Direct && id.is_canonical())
        .collect();
    let numbers = people
        .iter()
        .filter_map(|lid| {
            let phone = lids.phone_of(lid)?;
            Some(format!("{} is {}", lid.0, shown(phone, lids)))
        })
        .collect();
    Note {
        numbers,
        notices: notices(&people, lids, list),
    }
}

pub(super) fn not_on_whatsapp(numbers: &[String]) -> String {
    match numbers {
        [number] => format!("{number} is not on WhatsApp. Check the number."),
        numbers => format!(
            "{} are not on WhatsApp. Check the numbers.",
            numbers.join(", ")
        ),
    }
}

#[derive(Clone, Copy)]
pub(super) enum List {
    Matched,
    Blocked,
    Granted,
}

pub(super) fn notices<'a>(
    people: impl IntoIterator<Item = &'a ChatId>,
    lids: &LidMap,
    list: List,
) -> Vec<String> {
    let people: BTreeSet<&ChatId> = people.into_iter().collect();
    [Missing::Lid, Missing::Number]
        .into_iter()
        .filter_map(|wanted| {
            let names: Vec<String> = people
                .iter()
                .filter(|id| missing(id, lids) == Some(wanted))
                .map(|id| shown(id, lids))
                .collect();
            notice(wanted, list, &names)
        })
        .collect()
}

fn notice(missing: Missing, list: List, names: &[String]) -> Option<String> {
    let count = names.len();
    let (what, under) = match (missing, count) {
        (_, 0) => return None,
        (Missing::Lid, 1) => ("the LID", "it"),
        (Missing::Lid, _) => ("the LIDs", "them"),
        (Missing::Number, 1) => ("the phone number", "the number"),
        (Missing::Number, _) => ("the phone numbers", "those numbers"),
    };
    let names = names.join(", ");
    Some(match list {
        List::Matched => format!(
            "The router does not know {what} of {names} yet, so messages that WhatsApp sends \
             under {under} do not match."
        ),
        List::Blocked => format!(
            "The router does not know {what} of {names} yet. Until it does, messages that \
             WhatsApp sends under {under} still get through."
        ),
        List::Granted => refused_sends(missing, count, what, &names),
    })
}

fn refused_sends(missing: Missing, count: usize, what: &str, names: &str) -> String {
    let (who, under) = match (missing, count) {
        (Missing::Lid, 1) => ("that person", "the LID"),
        (Missing::Lid, _) => ("those people", "their LIDs"),
        (Missing::Number, 1) => ("that person", "the number"),
        (Missing::Number, _) => ("those people", "their numbers"),
    };
    format!(
        "The router does not know {what} of {names} yet, so it refuses what the bot sends to \
         {who} under {under}."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::LidPhone;

    const PHONE: &str = "5500000000000@s.whatsapp.net";
    const LID: &str = "100000000000000@lid";
    const GROUP: &str = "120363000000000000@g.us";

    fn id(raw: &str) -> ChatId {
        ChatId(raw.to_owned())
    }

    #[test]
    fn a_number_is_8_to_15_digits_with_its_punctuation() {
        for (text, digits) in [
            ("12345678", "12345678"),
            ("123456789012345", "123456789012345"),
            ("+55 (00) 00000-0000", "5500000000000"),
        ] {
            assert_eq!(typed(text), Some(Typed::Number(digits.to_owned())));
        }
        for text in ["", "1234567", "1234567890123456", "55.00000000", "fixture"] {
            assert_eq!(typed(text), None, "{text}");
        }
    }

    #[test]
    fn a_complete_id_is_kept_as_typed_and_a_person_is_no_group() {
        for text in [PHONE, LID, GROUP] {
            assert_eq!(typed(text), Some(Typed::Id(id(text))));
        }
        for text in ["5500000000000:3@s.whatsapp.net", "status@broadcast"] {
            assert_eq!(typed(text), None, "{text}");
        }
        assert_eq!(person(LID), Some(Typed::Id(id(LID))));
        assert_eq!(person(GROUP), None);
    }

    #[test]
    fn a_person_is_shown_by_number_when_the_router_knows_it() {
        let mut lids = LidMap::default();
        assert_eq!(shown(&id(PHONE), &lids), "+5500000000000");
        assert_eq!(shown(&id(LID), &lids), LID);
        let unmatched = notices([&id(PHONE), &id(LID)], &lids, List::Matched);
        assert_eq!(unmatched.len(), 2);
        assert!(unmatched[0].contains("the LID of +5500000000000 yet"));
        assert!(unmatched[1].contains(&format!("the phone number of {LID} yet")));
        let open = notices([&id(LID)], &lids, List::Blocked);
        assert!(open[0].contains("sends under the number still get through"));

        lids.learn(&LidPhone::new(LID, PHONE).unwrap());

        assert_eq!(shown(&id(LID), &lids), "+5500000000000");
        for list in [List::Matched, List::Blocked] {
            assert_eq!(notices([&id(PHONE), &id(LID)], &lids, list), [""; 0],);
        }
    }

    #[test]
    fn a_notice_about_granted_people_counts_them() {
        let people = [
            id(PHONE),
            id("5500000000001@s.whatsapp.net"),
            id(LID),
            id("100000000000001@lid"),
        ];

        let refused = notices(&people, &LidMap::default(), List::Granted);

        assert_eq!(
            refused,
            [
                "The router does not know the LIDs of +5500000000000, +5500000000001 yet, so it \
                 refuses what the bot sends to those people under their LIDs.",
                "The router does not know the phone numbers of 100000000000000@lid, \
                 100000000000001@lid yet, so it refuses what the bot sends to those people under \
                 their numbers.",
            ]
        );
    }
}
