use std::collections::BTreeSet;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;

use nostr::prelude::*;
use nostr_sdk::local_relay::{QueryPolicy, QueryPolicyResult};

use super::{APP_DATA, CALL, INBOX, PUSH_SUBSCRIPTION};

/// Narrows each filter to what the reader may see. The relay applies the result to the events it has and to those to come.
#[derive(Debug)]
pub struct ReadRules;

type Refusal = (MachineReadablePrefix, &'static str);

impl ReadRules {
    fn check(&self, filter: &mut Filter, reader: Option<&PublicKey>) -> Result<(), Refusal> {
        let restricted = |reason| (MachineReadablePrefix::Restricted, reason);
        let asked = filter.kinds.clone().unwrap_or_default();
        let has = |kind: Kind| asked.contains(&kind);

        let wraps = asked.is_empty() || has(Kind::GiftWrap) || has(CALL);
        let own = has(Kind::EventDeletion)
            || has(Kind::RequestToVanish)
            || has(PUSH_SUBSCRIPTION)
            || APP_DATA.into_iter().any(has);
        if !wraps && !own {
            // Public lists, or kinds that are never here.
            return Ok(());
        }
        if usize::from(wraps) + usize::from(own) + usize::from(has(INBOX)) > 1 {
            return Err(restricted(
                "ask for messages, for your own events and for kind 10050 in separate filters",
            ));
        }
        let Some(reader) = reader.copied() else {
            return Err((
                MachineReadablePrefix::AuthRequired,
                "authenticate to read what is yours",
            ));
        };
        if wraps {
            let name = reader.to_hex();
            let others = filter.generic_tags.get(&SingleLetterTag::LOWERCASE_P);
            if others.is_some_and(|others| others.iter().any(|other| **other != name)) {
                return Err(restricted("you can only read the messages sent to you"));
            }
            let mut kinds: BTreeSet<Kind> = [Kind::GiftWrap, CALL]
                .into_iter()
                .filter(|kind| has(*kind))
                .collect();
            if kinds.is_empty() {
                kinds.insert(Kind::GiftWrap);
            }
            filter.kinds = Some(kinds);
            filter
                .generic_tags
                .insert(SingleLetterTag::LOWERCASE_P, BTreeSet::from([name]));
        } else {
            let others = filter.authors.as_ref();
            if others.is_some_and(|others| others.iter().any(|other| *other != reader)) {
                return Err(restricted(
                    "you can only read your own data, deletions and subscriptions",
                ));
            }
            filter.authors = Some(BTreeSet::from([reader]));
        }
        Ok(())
    }
}

impl QueryPolicy for ReadRules {
    fn admit_query<'a>(
        &'a self,
        query: &'a mut Filter,
        _addr: &'a SocketAddr,
        public_key: Option<&'a PublicKey>,
    ) -> Pin<Box<dyn Future<Output = QueryPolicyResult> + Send + 'a>> {
        let result = match self.check(query, public_key) {
            Ok(()) => QueryPolicyResult::Accept,
            Err((prefix, message)) => QueryPolicyResult::reject(prefix, message),
        };
        Box::pin(std::future::ready(result))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(filter: Filter, reader: Option<PublicKey>) -> Result<Filter, MachineReadablePrefix> {
        let mut filter = filter;
        match ReadRules.check(&mut filter, reader.as_ref()) {
            Ok(()) => Ok(filter),
            Err((prefix, _)) => Err(prefix),
        }
    }

    #[test]
    fn a_message_is_for_its_recipient() {
        let (me, other) = (Keys::generate().public_key(), Keys::generate().public_key());
        let wraps = || Filter::new().kind(Kind::GiftWrap);
        let mine = Ok(wraps().pubkey(me));

        assert_eq!(
            check(wraps().pubkey(me), None),
            Err(MachineReadablePrefix::AuthRequired)
        );
        assert_eq!(check(wraps().pubkey(me), Some(me)), mine);
        assert_eq!(check(wraps(), Some(me)), mine);
        assert_eq!(check(Filter::new(), Some(me)), mine);
        assert_eq!(check(Filter::new().pubkey(me), Some(me)), mine);
        for filter in [
            wraps().pubkey(other),
            wraps().pubkeys([me, other]),
            Filter::new().pubkey(other),
        ] {
            assert_eq!(
                check(filter, Some(me)),
                Err(MachineReadablePrefix::Restricted)
            );
        }
    }

    #[test]
    fn unknown_kinds_do_not_open_a_way() {
        let (me, other) = (Keys::generate().public_key(), Keys::generate().public_key());
        let both = Filter::new().kinds([Kind::EncryptedDirectMessage, Kind::GiftWrap]);
        assert_eq!(
            check(both.clone().pubkey(other), None),
            Err(MachineReadablePrefix::AuthRequired)
        );
        assert_eq!(
            check(both, Some(me)),
            Ok(Filter::new().kind(Kind::GiftWrap).pubkey(me))
        );
        let calls = Filter::new().kinds([CALL, Kind::TextNote]);
        assert_eq!(
            check(calls.clone(), None),
            Err(MachineReadablePrefix::AuthRequired)
        );
        assert_eq!(
            check(calls, Some(me)),
            Ok(Filter::new().kind(CALL).pubkey(me))
        );
        let all = Filter::new().kinds([CALL, Kind::GiftWrap]);
        assert_eq!(check(all.clone(), Some(me)), Ok(all.pubkey(me)));
        let notes = Filter::new().kind(Kind::TextNote);
        assert_eq!(check(notes.clone(), None), Ok(notes));
    }

    #[test]
    fn the_rest_is_for_its_author_but_the_lists() {
        let (me, other) = (Keys::generate().public_key(), Keys::generate().public_key());
        for kind in [
            Kind::EventDeletion,
            Kind::RequestToVanish,
            PUSH_SUBSCRIPTION,
            APP_DATA[0],
            APP_DATA[1],
        ] {
            let events = Filter::new().kind(kind);
            assert_eq!(
                check(events.clone(), None),
                Err(MachineReadablePrefix::AuthRequired)
            );
            assert_eq!(
                check(events.clone(), Some(me)),
                Ok(events.clone().author(me))
            );
            assert_eq!(
                check(events.author(other), Some(me)),
                Err(MachineReadablePrefix::Restricted)
            );
        }
        let lists = Filter::new().kind(INBOX).author(other);
        assert_eq!(check(lists.clone(), None), Ok(lists));
        for mixed in [
            [Kind::GiftWrap, INBOX],
            [Kind::GiftWrap, Kind::EventDeletion],
            [Kind::GiftWrap, APP_DATA[0]],
            [INBOX, PUSH_SUBSCRIPTION],
            [INBOX, APP_DATA[1]],
        ] {
            let filter = Filter::new().kinds(mixed);
            assert_eq!(
                check(filter, Some(me)),
                Err(MachineReadablePrefix::Restricted)
            );
        }
    }
}
