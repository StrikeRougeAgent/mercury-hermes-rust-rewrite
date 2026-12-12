use super::*;
use hermes_engine::credentials::EndpointStore;
use reliquary_memory::{LiveProcessingSelection, ProcessingState};
use std::time::{Duration, Instant};

fn finished_report(memory: &EmbeddedMemory, owner: OwnerId) -> reliquary_memory::ProcessingReport {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        {
            let jobs = memory.jobs.lock().unwrap();
            let (_, job) = &jobs[&owner];
            if job.is_finished() {
                return job.poll().unwrap();
            }
        }
        assert!(Instant::now() < deadline, "move processing did not finish");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[tokio::test]
async fn resume_move_routes_processing_to_the_private_owner_and_consumes_ready_jobs() {
    tokio::task::spawn_blocking(|| {
        let temp = tempfile::tempdir().unwrap();
        let library = hermes_library::Library::open(temp.path().join("profile")).unwrap();
        let home = library.root();
        ProfileSettings::update(
            home,
            json!({"memory_ego_enabled": true}).as_object().unwrap(),
        )
        .unwrap();
        let memory = crate::storage::open(&library, "default", true)
            .unwrap()
            .unwrap();
        let chat = library.create_session(None, None).unwrap();
        let binding = memory.binding_for_new_session(&chat).unwrap().unwrap();
        let (owner, instance) = memory.route(&binding).unwrap();
        let phy = memory.retention_phy.unwrap();
        let config = Config {
            base_url: "http://127.0.0.1:1/v1".into(),
            model: "unused-fixture".into(),
            ..Config::default()
        };
        let route = ProviderRoute::new(config.clone(), None);
        let destination = Some(phy.as_bytes());
        assert!(
            !memory
                .resume_move(&binding, destination, "transfer", &route)
                .unwrap()
        );
        assert!(memory.jobs.lock().unwrap().is_empty());

        let endpoint = EndpointStore::open(&home.join("providers"))
            .unwrap()
            .save(Some("embedding"), "Fixture", &config)
            .unwrap();
        ProfileSettings::update(
            home,
            json!({"memory_embedding": {"endpoint_id": endpoint.id, "dimensions": 8}})
                .as_object()
                .unwrap(),
        )
        .unwrap();

        assert!(
            !memory
                .resume_move(&binding, destination, "transfer", &route)
                .unwrap()
        );
        let report = finished_report(&memory, owner);
        assert!(report.insomnia.phy_counts_visible, "{report:?}");
        assert_ne!(report.state, ProcessingState::Ready, "{report:?}");
        assert!(
            !memory
                .resume_move(&binding, destination, "transfer", &route)
                .unwrap()
        );
        let (_, job) = memory.jobs.lock().unwrap().remove(&owner).unwrap();
        job.join().unwrap();

        // A specific stage reports Ready on an empty owner without calling inference.
        let runtime = memory
            .runtime_on_route(owner, instance, &route)
            .unwrap()
            .unwrap();
        let ready = instance
            .start_live_processing_stage(
                owner,
                &runtime,
                Some(phy),
                1,
                LiveProcessingSelection::Dream,
            )
            .unwrap();
        memory
            .jobs
            .lock()
            .unwrap()
            .insert(owner, ("move:transfer".into(), ready));
        let report = finished_report(&memory, owner);
        assert_eq!(report.state, ProcessingState::Ready, "{report:?}");
        assert!(
            memory
                .resume_move(&binding, destination, "transfer", &route)
                .unwrap()
        );
        assert!(memory.jobs.lock().unwrap().is_empty());
    })
    .await
    .unwrap();
}
