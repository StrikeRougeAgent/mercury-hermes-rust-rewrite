use super::*;
use crate::intake::{LinkedDevice, owner_tests::Fixture as Owner, parse_envelope};
use mercury_gateway_core::messaging::{
    AccessPolicy, AdapterConfig, AttachmentManifest, Disposition, MediaPurpose, RoomPolicy,
    test_support,
};
use std::collections::HashSet;

const PEER: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";

#[tokio::test]
async fn a_failed_group_admission_replays_from_the_last_committed_frame() {
    timeout(Duration::from_secs(30), replay(false))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_failed_first_frame_can_be_resumed() {
    timeout(Duration::from_secs(30), replay(true))
        .await
        .unwrap();
}

async fn replay(first: bool) {
    let (daemon, url, server) = Fixture::start().await;
    let profile = tempfile::tempdir().unwrap();
    let model = test_support::Model::new().await;
    let local = LinkedDevice {
        aci: Uuid::parse_str(ACI).unwrap(),
        number: Some(NUMBER),
        device: 2,
    };
    let device = Device::new(&url, ACI).unwrap();
    let direct = json!({"sourceUuid":PEER, "timestamp":1, "dataMessage":{"message":"hello"}});
    let note = json!({"sourceUuid":ACI, "sourceDevice":2,
        "syncMessage":{"sentMessage":{"timestamp":2,"destinationUuid":ACI,"message":"reminder"}}});
    let group = json!({"sourceUuid":PEER, "timestamp":3, "dataMessage":{
        "message":"attached", "groupInfo":{"groupId":"group1"}, "attachments":[{"id":"one"}]}});
    for retry in [false, true] {
        let (ready, mut connected) = mpsc::unbounded_channel();
        let config = AdapterConfig {
            name: "signal-fixture".into(),
            factory: Arc::new(Owner(ready)),
            policy: AccessPolicy {
                users: [format!("aci:{PEER}"), format!("aci:{ACI}")]
                    .into_iter()
                    .collect(),
                rooms: [("group1".into(), RoomPolicy::default())]
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
        };
        let gateway = model.gateway(profile.path(), vec![config]).await;
        let ingress = connected.recv().await.unwrap();
        let (mut link, incoming) = Link::intake(device.clone(), local, ingress.clone())
            .await
            .unwrap();
        while !matches!(link.state(), Readiness::Ready { .. }) {
            link.changed().await.unwrap();
        }
        assert_eq!(
            daemon.resumed.lock().unwrap().as_deref(),
            retry.then_some("50-2")
        );
        let send = |id, envelope: &Value| {
            let data = json!({"account":NUMBER,"envelope":envelope});
            let bytes = format!("id: 50-{id}\r\nevent: receive\r\ndata: {data}\r\n\r\n");
            let streams = daemon.streams.lock().unwrap();
            for chunk in bytes.as_bytes().chunks(23) {
                streams
                    .last()
                    .unwrap()
                    .send(Bytes::copy_from_slice(chunk))
                    .unwrap();
            }
        };
        daemon.say(": keepalive\n\n");
        if !first {
            send(1, &direct);
            send(1, &note); // Same stream ID, distinct logical input.
            daemon.say(
                "id: 50-2\nevent: receive\ndata: {\"account\":\"+15550100\",\"exception\":{}}\n\n",
            );
        }
        send(3, &group);
        // A malformed next event stops the second run after the group commit.
        daemon.say("id: 50-4\nevent: receive\ndata: [\n\n");
        let mut staged = None;
        let error = incoming
            .run(HashSet::new, async |event| {
                assert_eq!(event.attachments[0].id, "one");
                if !retry {
                    return Ok(vec![]);
                }
                let manifest = AttachmentManifest {
                    name: "note.txt".into(),
                    size: Some(5),
                    sha256: None,
                };
                let grant = ingress
                    .authorize_media(
                        event.media_source(),
                        manifest,
                        MediaPurpose::Attachment,
                        Duration::from_secs(60),
                    )
                    .await?;
                let file = ingress
                    .stage_attachment(grant, || async { Ok(&b"hello"[..]) })
                    .await?;
                staged = Some(file.clone());
                Ok(vec![("one".into(), file)])
            })
            .await
            .unwrap_err();
        if retry {
            assert!(error.to_string().contains("Malformed Signal event"));
        } else {
            assert_eq!(
                error.downcast_ref(),
                Some(&mercury_gateway_core::messaging::GatewayError::Invalid)
            );
        }
        drop(link);
        for (envelope, files) in [
            (&direct, vec![]),
            (&note, vec![]),
            (
                &group,
                staged
                    .into_iter()
                    .map(|file| ("one".into(), file))
                    .collect(),
            ),
        ] {
            if (envelope == &group && !retry) || (first && envelope != &group) {
                continue;
            }
            let event = parse_envelope(local, &HashSet::new(), envelope).unwrap();
            let result = event.submit(&ingress, files, None).await.unwrap();
            assert_eq!(result.receipts[0].disposition, Disposition::Accepted);
            assert!(result.receipts[0].repeated);
        }
        drop(ingress);
        gateway.shutdown().await.unwrap();
    }
    server.stop().await;
}
