#[cfg(test)]
mod tests {
    use super::*;
    use crate::authority::*;
    use crate::{EffectActor, MAX_PROMPT_BYTES};
    use crate::peer_routes::initial_route_generation;
    use crate::session_loop::LoopOccurrence;
    use crate::GenerationOptions;
    use serde_json::json;

    fn receipt(id: &str, text: &str) -> Receipt {
        Receipt {
            id: id.into(),
            input_id: Some(format!("input-{id}")),
            loop_occurrence: None,
            text: text.into(),
            original_text_digest: None,
            attachments: Vec::new(),
            rewound_attachments_digest: None,
            model: "fixture-model".into(),
            options: GenerationOptions::default(),
            admitted_endpoint: None,
            sequence: 1,
            generation: 0,
            route_generation: initial_route_generation(),
            peer_admission: None,
            owner_epoch: None,
            status: "queued".into(),
            outcome: None,
            result: None,
            turn_index: None,
            legacy_turn_hint: None,
            admitted_ns: 1,
            committed_ns: None,
            python_selection: None,
            python_delivery: None,
            unattended: false,
            model_route_pinned: None,
            channel: None,
            ordinary_chat: false,
            member_turn: None,
            verified_login: None,
            governed_memory: None,
            capture: None,
            memory_retention: None,
            group: None,
            actor: Some(EffectActor::operator(None)),
            workspace: None,
        }
    }

    fn producer(id: &str, text: &str) -> Receipt {
        let mut row = receipt(id, text);
        row.actor = Some(EffectActor::producer("delegated"));
        row.unattended = true;
        row
    }

    fn queue(rows: Vec<Receipt>) -> Authority {
        let mut authority = Authority::default();
        authority.receipts = rows.into();
        authority
    }

    fn claim(authority: &mut Authority) -> Claim {
        authority
            .claim(0, 7, false, true, || true)
            .expect("head claimed")
    }

    fn ids(claim: &Claim) -> Vec<&str> {
        claim.members.iter().map(|member| member.id.as_str()).collect()
    }

    #[test]
    fn a_compatible_prefix_claims_together_at_one_generation() {
        let mut authority = queue(vec![
            receipt("a", "first"),
            receipt("b", "second"),
            receipt("c", "third"),
        ]);
        authority.receipts[1].admitted_ns = 0;
        let claim = claim(&mut authority);
        assert_eq!(ids(&claim), ["a", "b", "c"]);
        assert_eq!(claim.head.id, "a");
        assert_eq!(claim.head.text, "first\n\nsecond\n\nthird");
        assert_eq!(authority.generation, 1);
        assert_eq!(authority.receipts[2].generation, 1);
        assert_eq!(authority.receipts[2].owner_epoch, Some(7));
        assert_eq!(authority.receipts[2].turn_index, Some(0));
        assert_eq!(authority.receipts[1].text, "second", "each receipt keeps its own input");
        assert!(authority.receipts[1].admitted_ns > 0, "a claim stamps an unstamped receipt");
        assert_eq!(authority.receipts[2].admitted_ns, 1, "an already stamped receipt keeps its time");
    }

    #[test]
    fn a_connector_claim_takes_one_receipt() {
        let mut authority = queue(vec![receipt("a", "first"), receipt("b", "second")]);
        let claim = authority.claim(0, 7, false, false, || true).expect("head claimed");
        assert_eq!(ids(&claim), ["a"]);
        assert_eq!(authority.receipts[1].status, "queued");
    }

    #[test]
    fn every_independent_shape_is_a_fifo_boundary() {
        let boundaries: Vec<(&str, fn(&mut Receipt))> = vec![
            ("parked", |row| row.status = "parked".into()),
            ("other route", |row| row.route_generation = 2),
            ("no actor", |row| row.actor = None),
            ("other model", |row| row.model = "another-model".into()),
            ("other options", |row| row.options.provider_group = Some("other".into())),
            ("loop wake", |row| row.loop_occurrence = Some(LoopOccurrence { loop_id: "loop".into(), ordinal: 1 })),
            ("channel input", |row| row.channel = Some(ChannelExecution::default())),
            ("group member", |row| row.group = Some(GroupMember {
                round: "round".into(), name: "name".into(), display: "display".into(),
                title: "title".into(), first: true,
            })),
        ];
        for (label, change) in boundaries {
            let mut follower = receipt("b", "second");
            change(&mut follower);
            let mut authority = queue(vec![receipt("a", "first"), follower]);
            let claim = claim(&mut authority);
            assert_eq!(ids(&claim), ["a"], "{label} must end the snapshot");
        }
    }

    #[test]
    fn every_key_field_separates_prompts() {
        let changes: Vec<(&str, fn(&mut Receipt))> = vec![
            ("actor", |row| row.actor = Some(EffectActor::operator(Some("acct".into())))),
            ("workspace", |row| row.workspace = Some("/srv/other".into())),
            ("model", |row| row.model = "another-model".into()),
            ("options", |row| row.options.temperature = Some(0.5)),
            ("ordinary chat", |row| row.ordinary_chat = true),
            ("pinned route", |row| row.model_route_pinned = Some(true)),
        ];
        for (label, change) in changes {
            let mut follower = receipt("b", "second");
            change(&mut follower);
            let mut authority = queue(vec![receipt("a", "first"), follower]);
            assert_eq!(ids(&claim(&mut authority)), ["a"], "a different {label} is another execution");
        }
    }

    #[test]
    fn a_scheduled_head_is_never_batched() {
        let mut head = receipt("a", "");
        head.loop_occurrence = Some(LoopOccurrence { loop_id: "loop".into(), ordinal: 1 });
        let mut authority = queue(vec![head, receipt("b", "second")]);
        assert!(authority.claim(0, 7, false, true, || false).is_none(), "a due loop still waits");
        let claim = authority.claim(0, 7, false, true, || true).expect("loop claimed");
        assert_eq!(ids(&claim), ["a"]);
    }

    #[test]
    fn scheduled_results_keep_their_own_execution() {
        let mut pinned = producer("b", "job");
        pinned.model_route_pinned = Some(true);
        let mut authority = queue(vec![producer("a", "first"), pinned]);
        assert_eq!(ids(&claim(&mut authority)), ["a"], "a pinned provider is never replayed");
        let mut cron = producer("b", "job");
        cron.input_id = Some("cron:daily".into());
        let mut authority = queue(vec![producer("a", "first"), cron]);
        assert_eq!(ids(&claim(&mut authority)), ["a"], "a scheduled run keeps its own turn");
        let mut webhook = producer("b", "job");
        webhook.input_id = Some("webhook:deploys:delivery-1".into());
        let mut authority = queue(vec![producer("a", "first"), webhook]);
        assert_eq!(ids(&claim(&mut authority)), ["a"], "a webhook delivery keeps its own receipt");
        let mut background = producer("b", "job");
        background.model_route_pinned = Some(false);
        let mut authority = queue(vec![producer("a", "first"), background]);
        assert_eq!(ids(&claim(&mut authority)), ["a", "b"], "an unpinned background result joins");
    }

    #[test]
    fn an_empty_prompt_takes_no_separator() {
        let mut authority = queue(vec![receipt("a", "first"), receipt("b", ""), receipt("c", "third")]);
        let claim = claim(&mut authority);
        assert_eq!(ids(&claim), ["a", "b", "c"]);
        assert_eq!(claim.head.text, "first

third");
    }

    #[test]
    fn a_plain_result_batch_joins_without_labels() {
        let mut authority = queue(vec![producer("a", "note one"), producer("b", "note two")]);
        let claim = claim(&mut authority);
        assert_eq!(ids(&claim), ["a", "b"]);
        assert_eq!(claim.head.text, "note one\n\nnote two");
    }

    #[test]
    fn a_mixed_batch_labels_results_as_internal() {
        let mut authority = queue(vec![
            receipt("a", "first"),
            producer("b", "background done"),
            receipt("c", "second"),
        ]);
        let claim = claim(&mut authority);
        assert_eq!(ids(&claim), ["a", "b", "c"]);
        assert_eq!(
            claim.head.text,
            "[User message]\nfirst\n\n\
             [Internal notification, not user input]\nbackground done\n\n\
             [User message]\nsecond"
        );
    }

    #[test]
    fn a_non_native_route_does_not_mix_results_with_prompts() {
        let mut authority = queue(vec![receipt("a", "first"), producer("b", "background done")]);
        authority.route.hosted_room = Some(HostedRoomLease { expires_at_ms: i64::MAX });
        let claim = authority.claim(0, 7, true, true, || true).expect("head claimed");
        assert_eq!(ids(&claim), ["a"], "a hosted route delivers its own reply envelope");
        let mut authority = queue(vec![producer("a", "note"), receipt("b", "second")]);
        authority.route.hosted_room = Some(HostedRoomLease { expires_at_ms: i64::MAX });
        let claim = authority.claim(0, 7, true, true, || true).expect("head claimed");
        assert_eq!(ids(&claim), ["a"], "a prompt joins a result only on the native route");
    }

    #[test]
    fn a_batch_keeps_every_attachment() {
        let dir = tempfile::tempdir().unwrap();
        let capture = |name: &str, url: &str| {
            mercury_engine::Attachment::capture_data_url(dir.path(), name.into(), url).unwrap()
        };
        let mut first = receipt("a", "first");
        first.attachments = vec![capture("one.txt", "data:text/plain;base64,aGVsbG8=")];
        let mut second = receipt("b", "second");
        second.attachments = vec![capture("two.txt", "data:text/plain;base64,d29ybGQ=")];
        let mut authority = queue(vec![first, second]);
        let claim = claim(&mut authority);
        let names: Vec<_> = claim.head.attachments.iter().map(|file| file.name.as_str()).collect();
        assert_eq!(names, ["one.txt", "two.txt"]);
    }

    #[test]
    fn the_snapshot_stops_before_the_prompt_limit() {
        let half = "x".repeat(MAX_PROMPT_BYTES / 2 - 10);
        let mut authority = queue(vec![receipt("a", &half), receipt("b", &half), receipt("c", &half)]);
        assert_eq!(ids(&claim(&mut authority)), ["a", "b"]);
    }

    #[test]
    fn a_terminal_row_is_not_a_live_member() {
        let mut authority = queue(vec![receipt("a", "first"), receipt("b", "second")]);
        claim(&mut authority);
        authority.receipts[1].status = "terminal".into();
        assert_eq!(authority.execution_members("a"), [0]);
    }

    #[test]
    fn a_generationless_row_is_its_own_member() {
        let authority = queue(vec![receipt("a", "first"), receipt("b", "second")]);
        assert_eq!(authority.execution_members("b"), [1]);
    }

    #[test]
    fn settling_one_member_settles_the_execution() {
        let mut authority = queue(vec![receipt("a", "first"), receipt("b", "second")]);
        claim(&mut authority);
        let members = authority.execution_members("b");
        authority.settle_members(&members, "complete", &json!({"text":"answer"}), Some(5));
        assert!(authority.receipts.iter().all(|row| row.status == "terminal"
            && row.outcome.as_deref() == Some("complete")
            && row.result == Some(json!({"text":"answer"}))
            && row.committed_ns == Some(5)));
    }

    #[test]
    fn fencing_one_member_fences_the_execution() {
        let mut authority = queue(vec![receipt("a", "first"), receipt("b", "second")]);
        claim(&mut authority);
        authority.fence_execution_unknown("b", &json!({"status":"unknown"}));
        assert!(authority.receipts.iter().all(|row| row.status == "unknown"
            && row.turn_index.is_none()
            && row.result == Some(json!({"status":"unknown"}))));
    }

    #[test]
    fn resolving_one_unknown_member_resolves_the_execution() {
        let mut authority = queue(vec![receipt("a", "first"), receipt("b", "second")]);
        claim(&mut authority);
        authority.fence_execution_unknown("a", &json!({"status":"unknown"}));
        let resolved = authority.resolve_unknown_execution("b").expect("follower resolves its execution");
        assert_eq!(resolved.id, "b");
        assert_eq!(resolved.outcome.as_deref(), Some("interrupted"));
        assert!(authority.receipts.iter().all(|row| row.status == "terminal"
            && row.outcome.as_deref() == Some("interrupted")
            && row.result.as_ref().is_some_and(|result| result["unknown_execution"] == true)));
    }

    #[test]
    fn a_steered_row_is_not_part_of_the_execution() {
        let mut authority = queue(vec![receipt("a", "first"), receipt("b", "second")]);
        claim(&mut authority);
        let mut steered = receipt("c", "third");
        steered.generation = 1;
        steered.owner_epoch = Some(7);
        steered.mark_steered(1, 7);
        authority.receipts.push_back(steered);
        assert_eq!(authority.execution_members("a"), [0, 1]);
    }

    #[test]
    fn an_unknown_member_outside_an_execution_keeps_the_original_refusal() {
        let mut authority = queue(vec![receipt("a", "first")]);
        authority.receipts[0].status = "unknown".into();
        assert!(authority.resolve_unknown_execution("a").is_some());
        let mut settled = queue(vec![receipt("a", "first")]);
        settled.receipts[0].status = "terminal".into();
        assert!(settled.resolve_unknown_execution("a").is_none());
        let mut partial = queue(vec![receipt("a", "first"), receipt("b", "second")]);
        claim(&mut partial);
        partial.receipts[0].status = "unknown".into();
        assert!(partial.resolve_unknown_execution("b").is_none(), "a started member is not resolvable");
    }

    #[test]
    fn bookkeeping_moves_every_named_member() {
        let mut authority = queue(vec![receipt("a", "first"), receipt("b", "second")]);
        claim(&mut authority);
        authority.receipts[0].committed_ns = Some(9);
        let members: Vec<usize> = (0..2).collect();
        authority.park_members(&members);
        assert!(authority.receipts.iter().all(|row| row.status == "parked" && row.turn_index.is_none()));
        authority.mark_members_unknown(&members);
        assert!(authority.receipts.iter().all(|row| row.status == "unknown"));
        authority.interrupt_members(&members, &json!({"status":"interrupted"}));
        assert!(authority.receipts.iter().all(|row| row.outcome.as_deref() == Some("interrupted")
            && row.committed_ns.is_none()
            && row.result == Some(json!({"status":"interrupted"}))));
    }
}
