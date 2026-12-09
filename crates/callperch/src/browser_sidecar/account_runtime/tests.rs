use std::{collections::VecDeque, future::pending};

use chromiumoxide::cdp::browser_protocol::page::FrameId;

use super::*;

fn info(id: &str, opener: Option<&str>) -> TargetInfo {
    TargetInfo {
        target_id: TargetId::new(id),
        r#type: "page".into(),
        title: "fixture".into(),
        url: "https://fixture.invalid/".into(),
        attached: false,
        opener_id: opener.map(TargetId::new),
        // A noopener pop-out keeps browser-reported opener identity even
        // though its document cannot access its opener.
        can_access_opener: false,
        opener_frame_id: opener.map(FrameId::new),
        parent_frame_id: None,
        browser_context_id: None,
        subtype: None,
    }
}

fn capture() -> (Discovery, CaptureTarget) {
    let mut history = CaptureHistory::default();
    let root = info("capture", None);
    history.created(&root);
    let mut discovery = Discovery {
        capture: Some(history),
        ..Discovery::default()
    };
    let token = discovery.bind(&root.target_id).unwrap();
    (discovery, token)
}

struct Snapshot {
    live: Vec<TargetInfo>,
    created: Vec<TargetInfo>,
    destroyed: Vec<TargetId>,
}

impl Snapshot {
    fn new(live: Vec<TargetInfo>) -> Self {
        Self {
            live,
            created: Vec::new(),
            destroyed: Vec::new(),
        }
    }
}

struct ScriptedBrowser<'a> {
    discovery: &'a Mutex<Discovery>,
    snapshots: Mutex<VecDeque<Result<Snapshot, ()>>>,
    requests: Mutex<Vec<TargetId>>,
    idle_opened: Mutex<bool>,
    ongoing_inventory: Option<Vec<TargetInfo>>,
}

impl<'a> ScriptedBrowser<'a> {
    fn new(discovery: &'a Mutex<Discovery>, snapshots: Vec<Result<Snapshot, ()>>) -> Self {
        Self {
            discovery,
            snapshots: Mutex::new(snapshots.into()),
            requests: Mutex::new(Vec::new()),
            idle_opened: Mutex::new(false),
            ongoing_inventory: None,
        }
    }

    fn assert_requests(&self, expected: &[&str]) {
        assert_eq!(
            self.requests.lock().unwrap().as_slice(),
            expected
                .iter()
                .copied()
                .map(TargetId::new)
                .collect::<Vec<_>>()
        );
        assert!(self.snapshots.lock().unwrap().is_empty());
    }
}

impl TargetCommands for ScriptedBrowser<'_> {
    async fn targets(&self) -> Result<Vec<TargetInfo>, ()> {
        let mut snapshot = match self.snapshots.lock().unwrap().pop_front() {
            Some(snapshot) => snapshot?,
            None => Snapshot::new(
                self.ongoing_inventory
                    .clone()
                    .expect("unexpected inventory"),
            ),
        };
        if *self.idle_opened.lock().unwrap() {
            snapshot.live.push(info("replacement-idle", None));
        }
        let mut discovery = self.discovery.lock().unwrap();
        let history = discovery.capture.as_mut().unwrap();
        for created in &snapshot.created {
            history.created(created);
        }
        for destroyed in &snapshot.destroyed {
            history.destroyed(destroyed);
        }
        Ok(snapshot.live)
    }

    async fn open_idle_tab(&self) -> Result<(), ()> {
        assert!(self.requests.lock().unwrap().is_empty());
        assert!(!std::mem::replace(
            &mut *self.idle_opened.lock().unwrap(),
            true
        ));
        Ok(())
    }

    async fn request_close(&self, target: &TargetId) {
        self.requests.lock().unwrap().push(target.clone());
    }
}

#[tokio::test]
async fn retires_transitive_pop_outs_while_preserving_setup_and_idle_tabs() {
    let (discovery, root) = capture();
    let discovery = Mutex::new(discovery);
    let unrelated = vec![
        info("setup", None),
        info("setup-pop-out", Some("setup")),
        info("idle-new-tab", None),
    ];
    let mut during_capture = Snapshot::new(unrelated.clone());
    // The capture and its first pop-out already closed. Chrome no longer
    // reports the grandchild's opener in the fresh inventory.
    during_capture.live.push(info("grandchild", None));
    during_capture.created = vec![
        info("setup-pop-out", Some("setup")),
        info("idle-new-tab", None),
        info("grandchild", Some("pop-out")),
        info("pop-out", Some("capture")),
    ];
    during_capture.destroyed = vec![TargetId::new("capture"), TargetId::new("pop-out")];
    let mut after_close = Snapshot::new(unrelated);
    after_close.destroyed = vec![TargetId::new("grandchild")];
    let browser = ScriptedBrowser::new(&discovery, vec![Ok(during_capture), Ok(after_close)]);

    let namespace = NamespaceRetirement::default();
    assert!(
        namespace
            .verify_cleanup(
                Instant::now() + Duration::from_secs(2),
                retire_targets(&browser, &discovery, root),
            )
            .await
    );
    // The account sidecar keeps serving with the same Chrome and setup tabs.
    assert!(namespace.supervise(async { Ok(()) }).await.is_ok());
    browser.assert_requests(&["grandchild"]);
    assert!(!*browser.idle_opened.lock().unwrap());
    assert!(discovery.lock().unwrap().capture.is_none());
}

#[tokio::test]
async fn retires_the_namespace_when_a_live_descendant_outlasts_cleanup() {
    let (mut discovery, root) = capture();
    let history = discovery.capture.as_mut().unwrap();
    history.destroyed(&root.0);
    history.created(&info("pop-out", Some("capture")));
    let discovery = Mutex::new(discovery);
    let mut browser = ScriptedBrowser::new(&discovery, Vec::new());
    // CDP continues to answer both inventory and close commands, but Chrome
    // keeps the pop-out live and sends no destruction event for it.
    browser.ongoing_inventory = Some(vec![info("pop-out", None), info("setup", None)]);
    let namespace = NamespaceRetirement::default();
    let by = Instant::now() + Duration::from_millis(100);
    let (verified, stopped) = timeout(Duration::from_secs(2), async {
        tokio::join!(
            namespace.verify_cleanup(by, retire_targets(&browser, &discovery, root)),
            namespace.supervise(pending()),
        )
    })
    .await
    .unwrap();

    assert!(!verified);
    assert!(Instant::now() >= by);
    assert!(stopped.is_err());
    let requests = browser.requests.lock().unwrap();
    assert!(!requests.is_empty());
    assert!(requests.iter().all(|id| *id == TargetId::new("pop-out")));
    assert!(discovery.lock().unwrap().capture.is_some());
}

#[tokio::test]
async fn rescans_for_a_pop_out_created_while_close_is_in_flight() {
    let (discovery, root) = capture();
    let discovery = Mutex::new(discovery);
    let mut during_close = Snapshot::new(vec![info("late-pop-out", None), info("setup", None)]);
    during_close.created = vec![info("late-pop-out", Some("capture"))];
    during_close.destroyed = vec![TargetId::new("capture")];
    let mut after_close = Snapshot::new(vec![info("setup", None)]);
    after_close.destroyed = vec![TargetId::new("late-pop-out")];
    let browser = ScriptedBrowser::new(
        &discovery,
        vec![
            Ok(Snapshot::new(vec![
                info("capture", None),
                info("setup", None),
            ])),
            Ok(during_close),
            Ok(after_close),
        ],
    );

    assert_eq!(retire_targets(&browser, &discovery, root).await, Ok(()));
    browser.assert_requests(&["capture", "late-pop-out"]);
}

#[tokio::test]
async fn preserves_the_signed_in_browser_when_the_capture_is_the_last_tab() {
    let (discovery, root) = capture();
    let discovery = Mutex::new(discovery);
    let targets = || Snapshot::new(vec![info("capture", None)]);
    let mut closed = Snapshot::new(Vec::new());
    closed.destroyed = vec![TargetId::new("capture")];
    let browser = ScriptedBrowser::new(&discovery, vec![Ok(targets()), Ok(targets()), Ok(closed)]);

    assert_eq!(retire_targets(&browser, &discovery, root).await, Ok(()));
    browser.assert_requests(&["capture"]);
    assert!(*browser.idle_opened.lock().unwrap());
}

#[tokio::test]
async fn close_request_and_missing_inventory_entry_do_not_prove_destruction() {
    let (discovery, root) = capture();
    let discovery = Mutex::new(discovery);
    let targets = || Snapshot::new(vec![info("capture", None), info("setup", None)]);
    let browser = ScriptedBrowser::new(
        &discovery,
        vec![
            Ok(targets()),
            Ok(targets()),
            Ok(Snapshot::new(Vec::new())),
            Err(()),
        ],
    );

    assert_eq!(retire_targets(&browser, &discovery, root).await, Err(()));
    browser.assert_requests(&["capture", "capture"]);
    assert!(discovery.lock().unwrap().capture.is_some());
}

#[tokio::test]
async fn reports_unknown_closure_when_fresh_inventory_fails_after_destroy() {
    let (mut discovery, root) = capture();
    discovery.capture.as_mut().unwrap().destroyed(&root.0);
    let discovery = Mutex::new(discovery);
    let browser = ScriptedBrowser::new(&discovery, vec![Err(())]);

    assert_eq!(retire_targets(&browser, &discovery, root).await, Err(()));
    browser.assert_requests(&[]);
    assert!(discovery.lock().unwrap().capture.is_some());
}

#[tokio::test]
async fn leaves_a_pop_out_without_proven_ownership_alone_and_retains_the_capture() {
    let (discovery, root) = capture();
    let discovery = Mutex::new(discovery);
    let mut ambiguous = info("ambiguous", None);
    ambiguous.opener_frame_id = Some(FrameId::new("unidentified-frame"));
    let mut snapshot = Snapshot::new(vec![ambiguous.clone(), info("setup", None)]);
    snapshot.created = vec![ambiguous];
    snapshot.destroyed = vec![TargetId::new("capture")];
    let browser = ScriptedBrowser::new(&discovery, vec![Ok(snapshot), Err(())]);

    assert_eq!(retire_targets(&browser, &discovery, root).await, Err(()));
    browser.assert_requests(&[]);
    assert!(discovery.lock().unwrap().capture.is_some());
}

#[test]
fn requires_an_observed_creation_and_refuses_to_retire_the_wrong_root() {
    let (mut discovery, _) = capture();
    let unrelated = TargetId::new("setup");
    assert!(discovery.bind(&unrelated).is_err());
    assert!(
        discovery
            .retirement(&CaptureTarget(unrelated), &[])
            .is_err()
    );
    assert!(discovery.capture.is_some());
    let mut unacknowledged = Discovery {
        capture: Some(CaptureHistory::default()),
        ..Discovery::default()
    };
    assert!(unacknowledged.bind(&TargetId::new("unobserved")).is_err());
    assert!(unacknowledged.capture.is_some());
}

#[tokio::test]
async fn an_unverified_target_id_retires_the_namespace_without_closing_an_unrelated_tab() {
    let (discovery, _) = capture();
    let discovery = Mutex::new(discovery);
    let browser = ScriptedBrowser::new(
        &discovery,
        vec![Ok(Snapshot::new(vec![info("setup", None)]))],
    );
    let namespace = NamespaceRetirement::default();
    let wrong_root = CaptureTarget(TargetId::new("setup"));
    assert!(
        !namespace
            .verify_cleanup(
                Instant::now() + Duration::from_secs(2),
                retire_targets(&browser, &discovery, wrong_root),
            )
            .await
    );
    assert!(namespace.supervise(async { Ok(()) }).await.is_err());
    browser.assert_requests(&[]);
    assert!(discovery.lock().unwrap().capture.is_some());
}

#[test]
fn refuses_to_verify_after_exceeding_the_discovery_history_limit() {
    let (mut discovery, root) = capture();
    let history = discovery.capture.as_mut().unwrap();
    history.destroyed(&root.0);
    for index in 0..MAX_TARGET_EVIDENCE {
        history.created(&info(&format!("target-{index}"), None));
    }
    assert!(discovery.retirement(&root, &[]).is_err());
    assert!(discovery.capture.is_some());
}
