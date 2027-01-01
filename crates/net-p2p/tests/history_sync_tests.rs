//! Messages from earlier months must reach people who join later or come back after a month ended,
//! also when the other side has already archived that month.

use std::sync::Arc;

use truongchat_net_p2p::{BlobStoreConfig, P2pConfig, TruongP2pService};
use truongchat_protocol::{
    CapabilityMutation, ChannelId, ChannelKind, ChannelMeta, ChatMessage, DeviceId, EpochId,
    GroupId, MessageId, UserProfile,
};
use truongchat_state_crdt::{
    LocalIdentity, StateStore, now_ms, previous_year_month, sign_capability,
    year_month_from_timestamp_ms, year_months_between,
};

const DAY_MS: u64 = 24 * 60 * 60 * 1000;

struct Client {
    service: TruongP2pService,
    identity: LocalIdentity,
}

async fn start(name: &str) -> Client {
    let identity = LocalIdentity::generate(DeviceId::generate());
    let state = Arc::new(StateStore::open_in_memory(identity.peer_id()).unwrap());
    let profile = UserProfile {
        display_name: name.into(),
        ..Default::default()
    };
    let config = P2pConfig {
        use_relays: false,
        blob_store: BlobStoreConfig::Memory,
        app_version: "history-test".into(),
    };
    let service = TruongP2pService::start(identity.clone(), profile, state, config)
        .await
        .expect("start loopback service");
    Client { service, identity }
}

/// A moment in the UTC month that is `back` months before this one, `minute` minutes into it.
fn in_month(back: usize, minute: u64) -> u64 {
    let now = now_ms();
    let wanted = year_months_between(0, now)[back].clone();
    let mut start = now - now % DAY_MS;
    while year_month_from_timestamp_ms(start) != wanted {
        start -= DAY_MS;
    }
    while year_month_from_timestamp_ms(start - DAY_MS) == wanted {
        start -= DAY_MS;
    }
    start + minute * 60_000
}

impl Client {
    fn write(&self, group: &GroupId, channel: &ChannelId, text: &str, at: u64) {
        let msg = ChatMessage {
            id: MessageId::generate(),
            group_id: group.clone(),
            channel_id: channel.clone(),
            author_id: self.identity.peer_id(),
            timestamp_ms: at,
            content: text.into(),
            edited_at_ms: None,
            deleted: false,
            reply_to: None,
            attachments: Vec::new(),
            link_preview: None,
            reactions: Vec::new(),
            pinned: false,
        };
        self.service.state().record_message(&msg).unwrap();
    }

    fn read(&self, group: &GroupId, channel: &ChannelId) -> Vec<String> {
        let (messages, _) = self.service.get_messages(group, channel, None, 50).unwrap();
        messages.into_iter().map(|m| m.content).collect()
    }

    fn archive_past_months(&self) {
        let current = year_month_from_timestamp_ms(now_ms());
        self.service.state().freeze_cold_shards(&current).unwrap();
    }

    async fn sync_from(&self, group: &GroupId, other: &Client) {
        self.service
            .sync_group_and_active_shards(group, other.service.node().endpoint_addr())
            .await
            .unwrap();
    }

    /// A group with a channel that began two months ago.
    async fn group_with_old_channel(&self) -> (GroupId, ChannelId) {
        let group = self
            .service
            .create_group("History".into(), None)
            .await
            .unwrap();
        let channel = ChannelMeta {
            id: ChannelId::generate(),
            group_id: group.id.clone(),
            name: "old-room".into(),
            topic: None,
            kind: ChannelKind::Text,
            position: 1,
            created_at_ms: in_month(2, 0),
            archived: false,
        };
        let cap = sign_capability(
            &self.identity,
            MessageId::generate().as_str().to_owned(),
            group.id.clone(),
            EpochId::INITIAL,
            now_ms(),
            CapabilityMutation::CreateChannel {
                channel: channel.clone(),
            },
        )
        .unwrap();
        self.service.state().apply_capability(&cap).unwrap();
        (group.id, channel.id)
    }

    async fn invite(&self, group: &GroupId, friend: &Client) {
        let (ticket, _) = self.service.create_invite_ticket(group, 600).unwrap();
        friend.service.join_group_by_ticket(&ticket).await.unwrap();
    }
}

#[test]
fn months_cross_the_new_year() {
    assert_eq!(previous_year_month("2027-01").unwrap(), "2026-12");
    assert_eq!(previous_year_month("2027-10").unwrap(), "2027-09");
    // Dec 20, 2026 to Jan 1, 2027.
    assert_eq!(
        year_months_between(1_797_724_800_000, 1_798_761_600_000),
        ["2027-01", "2026-12"]
    );
    assert_eq!(
        year_months_between(u64::MAX, 1_798_761_600_000),
        ["2027-01"]
    );
    assert_eq!(year_months_between(0, 1_798_761_600_000).len(), 600);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn someone_who_joins_later_gets_earlier_months() {
    for archived in [false, true] {
        let alice = start("Alice").await;
        let bob = start("Bob").await;
        let (group, channel) = alice.group_with_old_channel().await;
        alice.write(&group, &channel, "two months ago", in_month(2, 1));
        alice.write(&group, &channel, "last month", in_month(1, 1));
        alice.write(&group, &channel, "this month", in_month(0, 0));
        if archived {
            alice.archive_past_months();
        }
        alice.invite(&group, &bob).await;
        bob.sync_from(&group, &alice).await;
        assert_eq!(
            bob.read(&group, &channel),
            ["two months ago", "last month", "this month"],
            "archived: {archived}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn someone_back_after_the_month_ended_gets_the_rest_of_it() {
    for (alice_archived, bob_archived) in
        [(false, false), (true, false), (false, true), (true, true)]
    {
        let alice = start("Alice").await;
        let bob = start("Bob").await;
        let (group, channel) = alice.group_with_old_channel().await;
        alice.write(&group, &channel, "before", in_month(1, 1));
        alice.invite(&group, &bob).await;
        bob.sync_from(&group, &alice).await;

        // Both write while they can't reach each other, then the month ends.
        alice.write(&group, &channel, "missed", in_month(1, 2));
        bob.write(&group, &channel, "written offline", in_month(1, 3));
        if alice_archived {
            alice.archive_past_months();
        }
        if bob_archived {
            bob.archive_past_months();
        }
        for _ in 0..2 {
            bob.sync_from(&group, &alice).await;
            alice.sync_from(&group, &bob).await;
        }
        let all = ["before", "missed", "written offline"];
        let case = format!("alice archived: {alice_archived}, bob archived: {bob_archived}");
        assert_eq!(bob.read(&group, &channel), all, "{case}");
        assert_eq!(alice.read(&group, &channel), all, "{case}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_month_that_just_ended_is_not_archived_yet() {
    let alice = start("Alice").await;
    let (group, channel) = alice.group_with_old_channel().await;
    alice.write(&group, &channel, "two months ago", in_month(2, 1));
    alice.write(&group, &channel, "last month", in_month(1, 1));
    alice.write(&group, &channel, "this month", in_month(0, 0));
    let current = year_month_from_timestamp_ms(now_ms());
    // Only last month is left to archive by hand: the older one went at the turn of the month.
    assert_eq!(
        alice.service.state().freeze_cold_shards(&current).unwrap(),
        1
    );
}
