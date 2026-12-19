use reborn_coordinator::{api, serve, store};
use reborn_core::{ByteRate, ByteSize, Secret};
use reborn_providers::net_guard::NetPolicy;
use reborn_testkit::alldebrid_mock::{AllDebridMock, MOCK_API_KEY, MockLink};
use reborn_testkit::http_origin::{FileSpec, HttpOrigin};
use reborn_testkit::nntp_server::{MockNntp, MockNntpConfig};
use reborn_testkit::synthetic;
use reborn_worker::coordinated::{self, LoopTiming};
use reborn_worker::runner::Overrides;
use reborn_worker::secrets::{MemorySecretStore, SecretStore, names};
use reborn_worker::*;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

struct Coord {
    url: String,
    store: store::Store,
    _dir: tempfile::TempDir,
}

async fn coordinator() -> Coord {
    let dir = tempfile::tempdir().unwrap();
    let st = store::Store::open(
        &dir.path().join("c.db"),
        store::QueueSettings {
            lease_secs: 30,
            heartbeat_secs: 1,
            max_attempts: 3,
        },
    )
    .unwrap();
    let salt = [1u8; 16];
    let state = api::state(
        st.clone(),
        api::AppConfig {
            nzb_dir: dir.path().join("nzb"),
            admin_password_hash: api::hash_password(&salt, "irrelevant-password"),
            admin_salt: salt,
            secure_cookies: false,
            trust_proxy: false,
            offline_after_secs: 300,
            recommended: Default::default(),
            telegram: Default::default(),
        },
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move {
        let _ = serve(l, state).await;
    });
    Coord {
        url,
        store: st,
        _dir: dir,
    }
}

async fn worker(
    c: &Coord,
    ad: &AllDebridMock,
    nntp: &MockNntp,
    name: &str,
) -> (Arc<WorkerContext>, tempfile::TempDir) {
    worker_with(c, ad, nntp, name, |_| {}).await
}

/// Like [`worker`], adjusting the worker's configuration first.
async fn worker_with(
    c: &Coord,
    ad: &AllDebridMock,
    nntp: &MockNntp,
    name: &str,
    tweak: impl FnOnce(&mut WorkerConfig),
) -> (Arc<WorkerContext>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = WorkerConfig::default();
    cfg.usenet_profiles.push(UsenetProfile {
        name: "main".into(),
        host: "127.0.0.1".into(),
        port: nntp.addr.port(),
        tls: false,
        username: Some("user".into()),
        max_connections: 2,
        newsgroups: vec!["alt.binaries.test".into()],
        segment_size: ByteSize(100_000),
        ca_pem: None,
        role: None,
        enabled: true,
    });
    cfg.active_usenet_profile = Some("main".into());
    cfg.limits.buffer_budget = ByteSize(4 * 1024 * 1024);
    tweak(&mut cfg);
    let secrets = Arc::new(MemorySecretStore::default());
    secrets
        .set(names::ALLDEBRID_API_KEY, &Secret::new(MOCK_API_KEY))
        .unwrap();
    secrets
        .set(&names::usenet_password("main"), &Secret::new("pass"))
        .unwrap();
    let mut ctx = WorkerContext::open(Paths::under(dir.path()), cfg, secrets).unwrap();
    ctx.overrides = Overrides {
        alldebrid_base_url: Some(ad.base_url()),
        policy: NetPolicy::LOCAL_TESTING,
        retry_base: Duration::from_millis(10),
        schedule_tick: Duration::from_millis(100),
        ..Default::default()
    };
    let enr = c
        .store
        .create_enrollment_token(name, 3600, api::now())
        .unwrap();
    // no consent → refused
    assert!(
        coordinated::join(&mut ctx, &c.url, &Secret::new(enr.clone()), name, false)
            .await
            .is_err()
    );
    coordinated::join(&mut ctx, &c.url, &Secret::new(enr), name, true)
        .await
        .unwrap();
    assert!(ctx.secrets.get(names::COORDINATOR_TOKEN).unwrap().is_some());
    (Arc::new(ctx), dir)
}

fn timing() -> LoopTiming {
    LoopTiming {
        idle_poll: Duration::from_millis(100),
        max_idle_poll: Duration::from_millis(200),
        min_heartbeat: Duration::from_millis(50),
        overview_poll: Duration::from_millis(50),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_workers_complete_all_jobs_once() {
    let c = coordinator().await;
    let ad = AllDebridMock::start().await;
    let origin = HttpOrigin::start().await;
    let nntp = MockNntp::start(MockNntpConfig::default()).await;
    let sizes = [250_000u64, 610_000, 99_999, 300_001];
    let mut links = String::new();
    for (i, sz) in sizes.iter().enumerate() {
        let url = origin.add(&format!("f{i}"), FileSpec::new(*sz, 100 + i as u64));
        let link = format!("https://hoster.example/file{i}");
        ad.add_link(
            &link,
            MockLink {
                filename: format!("file{i}.bin"),
                size: *sz,
                download_urls: vec![url],
                delayed_polls: 0,
                error: None,
            },
        );
        links.push_str(&link);
        links.push('\n');
    }
    assert_eq!(
        c.store.import_links(&links, 0, api::now()).unwrap().added,
        4
    );

    let (w1, _d1) = worker(&c, &ad, &nntp, "w1").await;
    let (w2, _d2) = worker(&c, &ad, &nntp, "w2").await;
    let stop = CancellationToken::new();
    let mut handles = vec![];
    for w in [&w1, &w2] {
        let client = Arc::new(coordinated::client_for(w).unwrap());
        handles.push(tokio::spawn(coordinated::run_loop(
            Arc::clone(w),
            client,
            stop.clone(),
            timing(),
            None,
        )));
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        let st = c.store.stats(api::now(), 300).unwrap();
        if st.jobs_completed == 4 {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "timeout: {st:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    stop.cancel();
    for h in handles {
        assert!(matches!(
            h.await.unwrap(),
            Ok(coordinated::LoopExit::Stopped)
        ));
    }
    let catalog = c.store.catalog(None, Some("confirmed"), 100).unwrap();
    assert_eq!(catalog.len(), 4);
    let mut expected_articles = 0u64;
    let mut jobs_with_par2 = 0usize;
    for row in &catalog {
        let raw = std::fs::read(
            c._dir
                .path()
                .join("nzb")
                .join(reborn_coordinator::nzb_storage::file_name(&row.nzb_id)),
        )
        .unwrap();
        let xml = reborn_coordinator::nzb_storage::decode(&raw, reborn_nzb::DEFAULT_MAX_NZB_BYTES)
            .unwrap();
        let nzb = reborn_nzb::Nzb::parse(&xml).unwrap();
        if nzb.files.len() >= 3 {
            jobs_with_par2 += 1;
        }
        expected_articles += nzb
            .files
            .iter()
            .map(|f| f.segments.len() as u64)
            .sum::<u64>();
        let i: usize = row
            .original_name
            .trim_start_matches("file")
            .trim_end_matches(".bin")
            .parse()
            .unwrap();
        assert_eq!(
            row.sha256.as_deref(),
            Some(synthetic::sha256_hex(100 + i as u64, sizes[i]).as_str())
        );
    }
    assert_eq!(
        jobs_with_par2, 1,
        "only the 610 KB file (>= 5 segments) gets default 5% PAR2; tiny files skip disproportionate overhead"
    );
    assert_eq!(
        nntp.article_count() as u64,
        expected_articles,
        "no duplicate publications"
    );
    let workers = c.store.list_workers(api::now(), 300).unwrap();
    assert_eq!(workers.iter().map(|w| w.jobs_completed).sum::<i64>(), 4);

    // the user-facing status: contact, network figures, no stale lease/error
    for w in [&w1, &w2] {
        let s = w.status.snapshot();
        assert!(s.coordinator_last_contact.is_some());
        assert!(s.coordinator_unreachable_since.is_none());
        assert!(s.lease_expires_at.is_none(), "no job in progress");
        assert!(s.last_error.is_none(), "{:?}", s.last_error);
        let n = s.network.expect("network figures polled");
        assert_eq!(n.workers_active, 2);
    }
    let n = w1.status.snapshot().network.unwrap();
    assert!(n.files_published_today >= 1, "{n:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn admin_cancel_stops_worker_posts() {
    let c = coordinator().await;
    let ad = AllDebridMock::start().await;
    let origin = HttpOrigin::start().await;
    let nntp = MockNntp::start(MockNntpConfig::default()).await;
    let size = 3_000_000;
    let mut spec = FileSpec::new(size, 9);
    spec.throttle_bps = 600_000; // ~5 s
    let url = origin.add("slow", spec);
    ad.add_link(
        "https://hoster.example/slow",
        MockLink {
            filename: "slow.bin".into(),
            size,
            download_urls: vec![url],
            delayed_polls: 0,
            error: None,
        },
    );
    c.store
        .import_links("https://hoster.example/slow", 0, api::now())
        .unwrap();
    let (w, _d) = worker(&c, &ad, &nntp, "w").await;
    let stop = CancellationToken::new();
    let client = Arc::new(coordinated::client_for(&w).unwrap());
    let h = tokio::spawn(coordinated::run_loop(
        Arc::clone(&w),
        client,
        stop.clone(),
        timing(),
        None,
    ));
    // wait until running, then cancel from the admin side
    let job_id = loop {
        let jobs = c.store.list_jobs(Some("running"), None, 10, 0).unwrap();
        if let Some(j) = jobs.first() {
            break j.id.clone();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    c.store.cancel_job(&job_id, api::now()).unwrap();
    tokio::time::sleep(Duration::from_millis(2500)).await; // > one heartbeat
    let posted_after_stop = nntp.article_count();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(
        nntp.article_count(),
        posted_after_stop,
        "no posts after the stop was received"
    );
    assert!((posted_after_stop as u64) < size.div_ceil(100_000));
    assert_eq!(c.store.job(&job_id).unwrap().state, "cancelled");
    stop.cancel();
    assert!(h.await.unwrap().is_ok());
}

#[tokio::test]
async fn leave_forgets_token() {
    let c = coordinator().await;
    let ad = AllDebridMock::start().await;
    let nntp = MockNntp::start(MockNntpConfig::default()).await;
    let (ctx, _d) = worker(&c, &ad, &nntp, "x").await;
    let mut ctx = Arc::try_unwrap(ctx).ok().unwrap();
    coordinated::leave(&mut ctx).unwrap();
    assert!(ctx.secrets.get(names::COORDINATOR_TOKEN).unwrap().is_none());
    assert!(!ctx.config.coordinator.enabled);
    assert!(coordinated::client_for(&ctx).is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn revoked_worker_stops_posting_promptly() {
    let c = coordinator().await;
    let ad = AllDebridMock::start().await;
    let origin = HttpOrigin::start().await;
    let nntp = MockNntp::start(MockNntpConfig::default()).await;
    let size = 3_000_000;
    let mut spec = FileSpec::new(size, 19);
    spec.throttle_bps = 600_000;
    let url = origin.add("rv", spec);
    ad.add_link(
        "https://hoster.example/rv",
        MockLink {
            filename: "rv.bin".into(),
            size,
            download_urls: vec![url],
            delayed_polls: 0,
            error: None,
        },
    );
    c.store
        .import_links("https://hoster.example/rv", 0, api::now())
        .unwrap();
    let (w, _d) = worker(&c, &ad, &nntp, "w").await;
    let stop = CancellationToken::new();
    let client = Arc::new(coordinated::client_for(&w).unwrap());
    let h = tokio::spawn(coordinated::run_loop(
        Arc::clone(&w),
        client,
        stop.clone(),
        timing(),
        None,
    ));
    let wid = loop {
        let jobs = c.store.list_jobs(Some("running"), None, 10, 0).unwrap();
        if let Some(j) = jobs.first() {
            break j.worker_id.clone().unwrap();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    c.store.revoke_worker(&wid, api::now()).unwrap();
    tokio::time::sleep(Duration::from_millis(2500)).await; // > one heartbeat
    let after = nntp.article_count();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(
        nntp.article_count(),
        after,
        "no posts after the revocation was noticed"
    );
    assert!((after as u64) < size.div_ceil(100_000));
    // the loop ends with an error: the coordinator no longer accepts this worker
    stop.cancel();
    let _ = h.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nick_titles_and_community_view() {
    let c = coordinator().await;
    let ad = AllDebridMock::start().await;
    let origin = HttpOrigin::start().await;
    let nntp = MockNntp::start(MockNntpConfig::default()).await;
    let size = 1_500_000;
    let mut spec = FileSpec::new(size, 21);
    spec.throttle_bps = 500_000; // ~3 s: long enough to be seen uploading
    let url = origin.add("film", spec);
    // a plain hoster link (no magnet, no provider id)
    ad.add_link(
        "https://hoster.example/film",
        MockLink {
            filename: "Film.2020.1080p.mkv".into(),
            size,
            download_urls: vec![url],
            delayed_polls: 0,
            error: None,
        },
    );
    c.store
        .import_links("https://hoster.example/film", 0, api::now())
        .unwrap();
    let (w, _d) = worker(&c, &ad, &nntp, "laptop").await;
    let mut ctx = Arc::into_inner(w).unwrap();
    ctx.config.nick = Some("Zeta".into());
    let w = Arc::new(ctx);
    let id = w.config.coordinator.worker_id.clone().unwrap();
    let stop = CancellationToken::new();
    let client = Arc::new(coordinated::client_for(&w).unwrap());
    let h = tokio::spawn(coordinated::run_loop(
        Arc::clone(&w),
        Arc::clone(&client),
        stop.clone(),
        timing(),
        None,
    ));
    // While uploading: the nick reached the coordinator and the heartbeat
    // carried the file name (the job's title).
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let v = c.store.community(api::now(), 300).unwrap().view(&id);
        if let Some(me) = v.online.iter().find(|o| o.you)
            && me.nick.as_deref() == Some("Zeta")
            && me.uploads.first().and_then(|u| u.title.as_deref()) == Some("Film.2020.1080p.mkv")
        {
            assert_eq!(me.status, "transferring");
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "not seen uploading: {v:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    loop {
        if c.store.stats(api::now(), 300).unwrap().jobs_completed == 1 {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "not completed");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // What the app shows on Home, over HTTP.
    let v = client
        .community()
        .await
        .unwrap()
        .expect("a coordinator with the view");
    assert!(v.enabled);
    assert_eq!(v.total_jobs_completed, 1);
    assert!(v.total_bytes_uploaded >= size);
    assert_eq!(v.ranking.len(), 1);
    assert_eq!(v.ranking[0].nick.as_deref(), Some("Zeta"));
    assert!(v.ranking[0].you);
    assert_eq!(v.recent[0].title.as_deref(), Some("Film.2020.1080p.mkv"));
    assert_eq!(v.recent[0].nick.as_deref(), Some("Zeta"));
    assert_eq!(
        (v.catalog.done, v.catalog.active, v.catalog.pending),
        (1, 0, 0)
    );
    // A new nick is shared once; nothing is sent while it does not change.
    w.status.want_nick(Some("nuevo".into()));
    coordinated::sync_nick(&client, &w.status, &id)
        .await
        .unwrap();
    assert_eq!(w.status.nick_to_send(&id), None);
    let row = c
        .store
        .list_workers(api::now(), 300)
        .unwrap()
        .into_iter()
        .find(|r| r.id == id)
        .unwrap();
    assert_eq!(row.nick.as_deref(), Some("nuevo"));
    stop.cancel();
    assert!(h.await.unwrap().is_ok());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn background_replica_lease_uses_the_matching_reseller_account() {
    use reborn_protocol::{ReplicaPoll, SpoolFingerprint};
    use reborn_testkit::nntp_server::StoredArticle;
    use std::sync::atomic::Ordering;

    let c = coordinator().await;
    let ad = AllDebridMock::start().await;
    let upload = MockNntp::start(MockNntpConfig {
        group_high: [
            ("alt.binaries.boneless".into(), 4_000_000_000),
            ("alt.binaries.test".into(), 80_000_000_000),
        ]
        .into(),
        ..Default::default()
    })
    .await;
    // The seed below was measured 600 s earlier (and is offline now, so no
    // cross-check waits for it): the reseller's numbering has grown like a
    // real spool's (~2 350 and ~320 articles/s).
    let replica = MockNntp::start(MockNntpConfig {
        greeting: 201,
        posting_allowed: false,
        group_high: [
            ("alt.binaries.boneless".into(), 36_851_580 + 2_350 * 600),
            ("alt.binaries.test".into(), 28_467_488_505 + 320 * 600),
        ]
        .into(),
        ..Default::default()
    })
    .await;
    let mut body = Vec::new();
    reborn_yenc::encode_part(
        &[0x42; 16],
        &reborn_yenc::PartHeader {
            name: "video.mkv",
            part: 1,
            total: 2,
            file_size: 32,
            offset: 0,
            file_crc32: None,
            line_len: 128,
        },
        &mut body,
    )
    .unwrap();
    replica.state.articles.lock().unwrap().insert(
        "present@mock.invalid".into(),
        StoredArticle {
            headers: String::new(),
            body: Some(body),
            part_crc32: None,
            part_offset: None,
            part_len: None,
        },
    );
    let (mut w, _dir) = worker(&c, &ad, &upload, "replica-worker").await;
    let ctx = Arc::get_mut(&mut w).unwrap();
    let mut profile = ctx.config.usenet_profiles[0].clone();
    let mut download = profile.clone();
    download.name = "download".into();
    download.role = Some(config::UsenetRole::Download);
    ctx.config.usenet_profiles.push(download);
    ctx.secrets
        .set(&names::usenet_password("download"), &Secret::new("pass"))
        .unwrap();
    profile.name = "reseller".into();
    profile.port = replica.addr.port();
    profile.role = Some(config::UsenetRole::Checker);
    ctx.config.source = Some(config::SourceKind::Alldebrid);
    ctx.config.usenet_profiles.push(profile);
    ctx.secrets
        .set(&names::usenet_password("reseller"), &Secret::new("pass"))
        .unwrap();

    let now = api::now();
    let old = now - 600;
    let token = c.store.create_enrollment_token("seed", 3600, old).unwrap();
    let (seed, _) = c
        .store
        .register_worker(&token, "seed", "linux", "0.1.12", old)
        .unwrap();
    let fingerprint = SpoolFingerprint {
        account_id: reborn_core::ids::random_name_id(),
        measured_at: old,
        high: [Some(36_851_580), None, Some(28_467_488_505)],
        known_highwinds: true,
    };
    c.store
        .record_replica_poll(
            &seed,
            &ReplicaPoll {
                fingerprints: vec![fingerprint],
                ready: vec![],
            },
            old,
        )
        .unwrap();

    let dir = c._dir.path().join("nzb");
    let xml = r#"<nzb><file poster="test" date="1" subject="video.mkv"><groups><group>alt.binaries.test</group></groups><segments><segment bytes="16" number="1">present@mock.invalid</segment><segment bytes="16" number="2">missing@mock.invalid</segment></segments></file></nzb>"#;
    let id = c
        .store
        .import_nzb(xml, "manual_import", None, "probable", &dir, now - 3600)
        .unwrap();
    let plan = reborn_coordinator::store::ReplicaPlan {
        nzb_id: id.clone(),
        version: 0,
        due: now,
        maintenance: false,
    };
    reborn_coordinator::replica::materialize(&c.store, &dir, &plan, now)
        .await
        .unwrap();
    let stop = CancellationToken::new();
    let client = Arc::new(coordinated::client_for(&w).unwrap());
    let run = tokio::spawn(coordinated::run_loop(
        w,
        client,
        stop.clone(),
        timing(),
        None,
    ));
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let summaries = c
                .store
                .nzb_replica_summaries(std::slice::from_ref(&id))
                .unwrap();
            if summaries[&id].status == "incomplete" {
                assert_eq!(summaries[&id].checks[0].worker, "replica-worker");
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    stop.cancel();
    run.await.unwrap().unwrap();
    assert_eq!(upload.state.group_commands.load(Ordering::Relaxed), 0);
    assert_eq!(upload.state.stat_commands.load(Ordering::Relaxed), 0);
    assert_eq!(replica.state.stat_commands.load(Ordering::Relaxed), 2);
    assert_eq!(replica.state.bodies_served.load(Ordering::Relaxed), 1);
    assert_eq!(replica.state.posts_received.load(Ordering::Relaxed), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn worker_reuses_binary_duplicate_from_different_link_without_posting() {
    use std::sync::atomic::Ordering;

    let c = coordinator().await;
    let ad = AllDebridMock::start().await;
    let origin = HttpOrigin::start().await;
    let nntp = MockNntp::start(MockNntpConfig::default()).await;

    // 320 KiB (> 3 * 64 KiB) exercises all 3 parallel Range windows (head, mid, tail).
    let file_size = 320_000u64;
    let url_a = origin.add("mirror-a", FileSpec::new(file_size, 4242));
    let url_b = origin.add("mirror-b", FileSpec::new(file_size, 4242));

    let link_a = "https://host-alpha.example/release-a";
    let link_b = "https://host-beta.example/release-b";
    ad.add_link(
        link_a,
        MockLink {
            filename: "movie_original.mkv".into(),
            size: file_size,
            download_urls: vec![url_a],
            delayed_polls: 0,
            error: None,
        },
    );
    ad.add_link(
        link_b,
        MockLink {
            filename: "renamed_mirror.mkv".into(),
            size: file_size,
            download_urls: vec![url_b],
            delayed_polls: 0,
            error: None,
        },
    );

    // Enqueue link_a first so it uploads and populates sample_hash.
    assert_eq!(
        c.store.import_links(link_a, 10, api::now()).unwrap().added,
        1
    );
    let (w, _d) = worker(&c, &ad, &nntp, "dedup-worker").await;
    let stop = CancellationToken::new();
    let client = Arc::new(coordinated::client_for(&w).unwrap());
    let run = tokio::spawn(coordinated::run_loop(
        Arc::clone(&w),
        client,
        stop.clone(),
        timing(),
        None,
    ));

    // Wait for link_a to complete.
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let jobs = c.store.list_jobs(None, None, 10, 0).unwrap();
            if jobs
                .iter()
                .any(|j| j.link == link_a && j.state == "completed")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();

    let posts_after_first = nntp.state.posts_received.load(Ordering::Relaxed);
    assert!(
        posts_after_first > 0,
        "first link must have posted articles"
    );

    // Now enqueue link_b (different hoster, different filename, identical bytes).
    assert_eq!(
        c.store.import_links(link_b, 0, api::now()).unwrap().added,
        1
    );

    // Wait for link_b to be marked reused.
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let jobs = c.store.list_jobs(None, None, 10, 0).unwrap();
            if jobs.iter().any(|j| j.link == link_b && j.state == "reused") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();

    stop.cancel();
    run.await.unwrap().unwrap();

    let jobs = c.store.list_jobs(None, None, 10, 0).unwrap();
    let job_a = jobs.iter().find(|j| j.link == link_a).unwrap();
    let job_b = jobs.iter().find(|j| j.link == link_b).unwrap();
    assert_eq!(job_a.state, "completed");
    assert_eq!(job_b.state, "reused");
    assert_eq!(job_a.nzb_id, job_b.nzb_id);
    assert_eq!(
        nntp.state.posts_received.load(Ordering::Relaxed),
        posts_after_first,
        "second link must not post a single article to NNTP"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn link_down_is_reported_with_delay_and_worker_moves_on() {
    let c = coordinator().await;
    let ad = AllDebridMock::start().await;
    let origin = HttpOrigin::start().await;
    let nntp = MockNntp::start(MockNntpConfig::default()).await;
    // a dead link (LINK_DOWN on infos AND unlock, i.e. confirmed) and a live one
    ad.add_link(
        "https://hoster.example/dead",
        MockLink {
            filename: "dead.bin".into(),
            size: 1000,
            download_urls: vec![],
            delayed_polls: 0,
            error: Some("LINK_DOWN".into()),
        },
    );
    let size = 200_000u64;
    let url = origin.add("live", FileSpec::new(size, 77));
    ad.add_link(
        "https://hoster.example/live",
        MockLink {
            filename: "live.bin".into(),
            size,
            download_urls: vec![url],
            delayed_polls: 0,
            error: None,
        },
    );
    c.store
        .import_links(
            "https://hoster.example/dead\nhttps://hoster.example/live",
            0,
            api::now(),
        )
        .unwrap();
    let (w, _d) = worker(&c, &ad, &nntp, "w").await;
    let stop = CancellationToken::new();
    let client = Arc::new(coordinated::client_for(&w).unwrap());
    let run = tokio::spawn(coordinated::run_loop(
        Arc::clone(&w),
        client,
        stop.clone(),
        timing(),
        None,
    ));

    // The dead job is reported down (for another account to re-check it at
    // once), not failed and not retried by the same account.
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let j = c
                .store
                .list_jobs(None, None, 10, 0)
                .unwrap()
                .into_iter()
                .find(|j| j.link.ends_with("/dead"))
                .unwrap();
            assert_ne!(j.state, "failed", "a first LINK_DOWN must not fail the job");
            if j.state == "retrying" && j.last_error.is_some() {
                assert!(
                    j.not_before <= api::now() + store::UNAVAILABLE_RECHECK_SECS as i64,
                    "no wait for other accounts: {j:?}"
                );
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    // The dead link was claimed once (no immediate retry); the worker moved
    // on and the live job completed while the dead one waits.
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let jobs = c.store.list_jobs(None, None, 10, 0).unwrap();
            if jobs
                .iter()
                .any(|j| j.link.ends_with("/live") && j.state == "completed")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    // and the dead job was not retried while the worker kept polling
    let dead = c
        .store
        .list_jobs(None, None, 10, 0)
        .unwrap()
        .into_iter()
        .find(|j| j.link.ends_with("/dead"))
        .unwrap();
    // claimed once; the first report of an account gives the attempt back
    assert_eq!(dead.attempts, 0, "no immediate retry: {dead:?}");
    assert_eq!(dead.state, "retrying");
    stop.cancel();
    run.await.unwrap().unwrap();
}

#[tokio::test]
async fn update_ready_drains_and_min_version_wakes_updater() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let c = coordinator().await;
    let ad = AllDebridMock::start().await;
    let nntp = MockNntp::start(MockNntpConfig::default()).await;
    let (ctx, _dir) = worker(&c, &ad, &nntp, "drain-worker").await;
    let client = Arc::new(coordinated::client_for(&ctx).unwrap());

    // Queue a link.
    c.store
        .import_links("https://hoster.example/drain-test", 0, api::now())
        .unwrap();

    // 1. When update_ready is true, the worker must park safely and not claim jobs.
    let ready = Arc::new(AtomicBool::new(true));
    let parked = Arc::new(AtomicBool::new(false));
    let wake = Arc::new(tokio::sync::Notify::new());
    let stop = CancellationToken::new();
    let run = tokio::spawn(coordinated::run_loop_with_updates(
        Arc::clone(&ctx),
        Arc::clone(&client),
        stop.clone(),
        timing(),
        None,
        coordinated::UpdateHooks {
            ready: Some(Arc::clone(&ready)),
            parked: Some(Arc::clone(&parked)),
            wake: Some(Arc::clone(&wake)),
        },
    ));

    tokio::time::timeout(Duration::from_secs(5), async {
        while !parked.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("worker should park safely when update_ready is set");

    tokio::time::sleep(Duration::from_millis(200)).await;
    let jobs = c.store.list_jobs(None, None, 10, 0).unwrap();
    assert_eq!(
        jobs[0].state, "pending",
        "job must stay pending while update_ready drain flag is set"
    );

    // 2. Enforce min_worker_version higher than current, clear drain flag:
    //    worker must still not claim the job, must record update_required_version,
    //    and must wake the updater.
    c.store
        .set_setting(store::KEY_MIN_WORKER_VERSION, Some("999.0.0"))
        .unwrap();
    let woken = wake.notified();
    ready.store(false, Ordering::Release);

    tokio::time::timeout(Duration::from_secs(5), woken)
        .await
        .expect("updater should be woken when coordinator requires a newer version");

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if ctx.status.snapshot().update_required_version.as_deref() == Some("999.0.0") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();

    let jobs = c.store.list_jobs(None, None, 10, 0).unwrap();
    assert_eq!(jobs[0].state, "pending");

    stop.cancel();
    run.await.unwrap().unwrap();
}

// A graceful stop mid-file must leave the lease intact (no `fail` call), and
// the restarted worker must reclaim the same assignment and resume from the
// local checkpoint without re-posting already-confirmed segments.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restart_mid_file_resumes_job_without_reposting_confirmed_articles() {
    use std::sync::atomic::Ordering;

    let c = coordinator().await;
    let ad = AllDebridMock::start().await;
    let origin = HttpOrigin::start().await;
    let nntp = MockNntp::start(MockNntpConfig::default()).await;

    // Large enough that the stop reliably lands mid-file (2000 segments at
    // the throttled rate below).
    let file_size = 200_000_000u64;
    let url = origin.add("movie", FileSpec::new(file_size, 31337));
    let link = "https://hoster.example/restart-movie";
    ad.add_link(
        link,
        MockLink {
            filename: "movie.bin".into(),
            size: file_size,
            download_urls: vec![url],
            delayed_polls: 0,
            error: None,
        },
    );
    assert_eq!(c.store.import_links(link, 0, api::now()).unwrap().added, 1);

    // Throttled: against local mocks the SIMD encoder posts 200 MB in under
    // a second, before any progress heartbeat; at 20 MB/s it takes ~10 s.
    let (w, _dir) = worker_with(&c, &ad, &nntp, "restart-worker", |cfg| {
        cfg.limits.upload = ByteRate(20_000_000);
    })
    .await;
    let stop = CancellationToken::new();
    let client = Arc::new(coordinated::client_for(&w).unwrap());
    let run = tokio::spawn(coordinated::run_loop(
        Arc::clone(&w),
        Arc::clone(&client),
        stop.clone(),
        timing(),
        None,
    ));

    // Wait until the job is uploading with some confirmed progress.
    let job_id = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let jobs = c.store.list_jobs(None, None, 10, 0).unwrap();
            let j = jobs.iter().find(|j| j.link == link).unwrap();
            if j.state == "running" && j.bytes_confirmed > 0 && j.bytes_confirmed < j.bytes_total {
                return j.id.clone();
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("job must be uploading before the stop");

    let confirmed_before = c
        .store
        .list_jobs(None, None, 10, 0)
        .unwrap()
        .iter()
        .find(|j| j.id == job_id)
        .unwrap()
        .bytes_confirmed;
    assert!(confirmed_before > 0, "segments confirmed before the stop");
    stop.cancel();
    run.await.unwrap().unwrap();
    let stopped = nntp.state.posts_received.load(Ordering::Relaxed);
    assert!(stopped > 0, "articles were posted before the stop");
    assert_eq!(nntp.state.duplicates_rejected.load(Ordering::Relaxed), 0);

    // No `fail` call: the job must still be held by this worker (running,
    // not requeued to retrying/failed) with an unbumped attempts counter.
    let j = c
        .store
        .list_jobs(None, None, 10, 0)
        .unwrap()
        .iter()
        .find(|j| j.id == job_id)
        .unwrap()
        .clone();
    assert_eq!(j.state, "running", "graceful stop must keep the lease");
    assert_eq!(j.attempts, 1, "no fail() → attempts unchanged");
    assert!(
        j.worker_id.as_deref().is_some(),
        "job stays assigned to this worker"
    );

    // Restart: a new loop with the same worker identity and checkpoint paths.
    let stop2 = CancellationToken::new();
    let client2 = Arc::new(coordinated::client_for(&w).unwrap());
    let run2 = tokio::spawn(coordinated::run_loop(
        Arc::clone(&w),
        client2,
        stop2.clone(),
        timing(),
        None,
    ));

    // The same job must complete.
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let j = c.store.job(&job_id).unwrap();
            if j.state == "completed" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("restarted worker must finish the job");
    stop2.cancel();
    run2.await.unwrap().unwrap();

    // No duplicate Message-IDs for already-confirmed segments.
    assert_eq!(
        nntp.state.duplicates_rejected.load(Ordering::Relaxed),
        0,
        "resume must not repost confirmed segments"
    );
    let jobs = c.store.list_jobs(None, None, 10, 0).unwrap();
    let j = jobs.iter().find(|j| j.id == job_id).unwrap();
    assert_eq!(j.state, "completed");
    assert_eq!(j.attempts, 1, "resume never bumped attempts");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn submits_completion_while_the_prefetched_link_is_still_resolving() {
    let c = coordinator().await;
    let ad = AllDebridMock::start().await;
    let origin = HttpOrigin::start().await;
    let nntp = MockNntp::start(MockNntpConfig::default()).await;
    // Job 1 is big enough to get PAR2 volumes (>= 5 segments), so the
    // finalize signal fires while volumes still upload.
    let size1 = 610_000u64;
    let size2 = 250_000u64;
    let url1 = origin.add("f1", FileSpec::new(size1, 11));
    let url2 = origin.add("f2", FileSpec::new(size2, 12));
    let link1 = "https://hoster.example/p1";
    let link2 = "https://hoster.example/p2";
    ad.add_link(
        link1,
        MockLink {
            filename: "p1.bin".into(),
            size: size1,
            download_urls: vec![url1],
            delayed_polls: 0,
            error: None,
        },
    );
    ad.add_link(
        link2,
        MockLink {
            filename: "p2.bin".into(),
            size: size2,
            download_urls: vec![url2],
            // The worker unlocks directly; a delayed link keeps the
            // prefetch resolving (polled every 5 s) while job 1 finishes.
            delayed_polls: 2,
            error: None,
        },
    );
    let links = format!("{link1},10\n{link2},0\n");
    assert_eq!(
        c.store.import_links(&links, 0, api::now()).unwrap().added,
        2
    );

    let (w1, _d1) = worker(&c, &ad, &nntp, "w1").await;
    let stop = CancellationToken::new();
    let client = Arc::new(coordinated::client_for(&w1).unwrap());
    let handle = tokio::spawn(coordinated::run_loop(
        Arc::clone(&w1),
        client,
        stop.clone(),
        timing(),
        None,
    ));

    tokio::time::timeout(Duration::from_secs(10), async {
        while ad.unlock_count(link2) == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the worker requested the second link");
    let prefetch_started = std::time::Instant::now();
    tokio::time::timeout(Duration::from_secs(5), async {
        while c.store.stats(api::now(), 300).unwrap().jobs_completed != 1 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the coordinator accepts the first result before the next link resolves");
    // Accepted while the second link was still being generated (it needs
    // two 5 s polls), and without unlocking it again.
    assert!(prefetch_started.elapsed() < Duration::from_secs(10));
    assert_eq!(ad.unlock_count(link2), 1);
    // Both jobs complete.
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        let st = c.store.stats(api::now(), 300).unwrap();
        if st.jobs_completed == 2 {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "timeout: {st:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    stop.cancel();
    assert!(matches!(
        handle.await.unwrap(),
        Ok(coordinated::LoopExit::Stopped)
    ));
    let catalog = c.store.catalog(None, Some("confirmed"), 100).unwrap();
    assert_eq!(catalog.len(), 2, "both jobs published");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dead_prefetched_link_is_failed_and_replaced() {
    let c = coordinator().await;
    let ad = AllDebridMock::start().await;
    let origin = HttpOrigin::start().await;
    let nntp = MockNntp::start(MockNntpConfig::default()).await;
    let size1 = 610_000u64;
    let size2 = 250_000u64;
    let size3 = 300_000u64;
    let url1 = origin.add("f1", FileSpec::new(size1, 21));
    let url3 = origin.add("f3", FileSpec::new(size3, 23));
    let link1 = "https://hoster.example/q1";
    let link2 = "https://hoster.example/q2";
    let link3 = "https://hoster.example/q3";
    ad.add_link(
        link1,
        MockLink {
            filename: "q1.bin".into(),
            size: size1,
            download_urls: vec![url1],
            delayed_polls: 0,
            error: None,
        },
    );
    ad.add_link(
        link2,
        MockLink {
            filename: "q2.bin".into(),
            size: size2,
            download_urls: vec![],
            delayed_polls: 0,
            // Dead link: the AllDebrid unlock fails.
            error: Some("LINK_DOWN".into()),
        },
    );
    ad.add_link(
        link3,
        MockLink {
            filename: "q3.bin".into(),
            size: size3,
            download_urls: vec![url3],
            delayed_polls: 0,
            error: None,
        },
    );
    let links = format!("{link1}\n{link2}\n{link3}\n");
    assert_eq!(
        c.store.import_links(&links, 0, api::now()).unwrap().added,
        3
    );

    let (w1, _d1) = worker(&c, &ad, &nntp, "w1").await;
    let stop = CancellationToken::new();
    let client = Arc::new(coordinated::client_for(&w1).unwrap());
    let handle = tokio::spawn(coordinated::run_loop(
        Arc::clone(&w1),
        client,
        stop.clone(),
        timing(),
        None,
    ));

    // Job 1 completes; the dead prefetched link is failed and replaced by
    // job 3 while the worker keeps running (no account problem).
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        let st = c.store.stats(api::now(), 300).unwrap();
        if st.jobs_completed == 2 {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "timeout: {st:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // The dead job was reported as failed (retrying).
    let dead = c
        .store
        .list_jobs(Some("retrying"), None, 100, 0)
        .unwrap()
        .into_iter()
        .find(|job| job.link == link2);
    assert!(dead.is_some(), "dead prefetched link reported as failed");

    stop.cancel();
    assert!(matches!(
        handle.await.unwrap(),
        Ok(coordinated::LoopExit::Stopped)
    ));
}
