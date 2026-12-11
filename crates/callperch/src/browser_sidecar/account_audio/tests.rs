use std::{f64::consts::TAU, time::Duration};

use base64::{Engine, engine::general_purpose::STANDARD};
use chromiumoxide::{
    Browser, BrowserConfig,
    cdp::browser_protocol::{
        fetch::{
            EnableParams, EventRequestPaused, FulfillRequestParams, HeaderEntry, RequestPattern,
        },
        page::NavigateParams,
    },
};
use futures_util::StreamExt as _;
use tokio::time::{Instant, sleep, timeout};

use super::*;

const ORIGIN: &str = "https://account-audio.callperch.test";
const FIXTURE: &str = include_str!("fixture.html");

// Run with a disposable X11 display and a sandboxed non-root Linux Chrome:
// CALLPERCH_TEST_CHROME=/usr/bin/google-chrome-stable xvfb-run -a cargo test --locked \
//     -p callperch --lib browser_sidecar::account_audio::tests::isolates_remote_pcm \
//     -- --ignored --exact --nocapture
#[tokio::test]
#[ignore = "requires native sandboxed Chrome and X11"]
async fn isolates_remote_pcm() {
    let profile = tempfile::tempdir().unwrap();
    let chrome = std::env::var_os("CALLPERCH_TEST_CHROME").expect("set the test Chrome path");
    let config = BrowserConfig::builder()
        .chrome_executable(chrome)
        .user_data_dir(profile.path())
        .with_head()
        .disable_default_args()
        .respect_https_errors()
        .arg("disable-background-networking")
        .arg("host-resolver-rules=MAP * ~NOTFOUND")
        .arg("autoplay-policy=no-user-gesture-required")
        .arg("disable-features=WebRtcHideLocalIpsWithMdns")
        .arg("no-first-run")
        .arg("no-default-browser-check")
        .build()
        .unwrap();
    let (mut browser, mut handler) = Browser::launch(config).await.expect("start fixture Chrome");
    let events = tokio::spawn(async move { while handler.next().await.is_some() {} });

    timeout(Duration::from_secs(50), run_fixture(&browser))
        .await
        .expect("two-tab fixture timed out");
    browser.close().await.unwrap();
    browser.wait().await.unwrap();
    events.abort();
}

async fn fixture_tab(browser: &Browser) -> Page {
    let page = browser.new_page("about:blank").await.unwrap();
    let mut requests = page.event_listener::<EventRequestPaused>().await.unwrap();
    let pattern = RequestPattern::builder()
        .url_pattern(format!("{ORIGIN}/*"))
        .build();
    page.execute(EnableParams::builder().pattern(pattern).build())
        .await
        .unwrap();

    let target = page.clone();
    tokio::spawn(async move {
        while let Some(request) = requests.next().await {
            let mut reply = FulfillRequestParams::new(request.request_id.clone(), 200);
            reply.response_headers = Some(vec![HeaderEntry::new("Content-Type", "text/html")]);
            reply.body = Some(STANDARD.encode(FIXTURE).into());
            if target.execute(reply).await.is_err() {
                break;
            }
        }
    });
    page
}

async fn navigate(page: &Page, url: &str) {
    let result = page.execute(NavigateParams::new(url)).await.unwrap().result;
    assert_eq!(result.error_text, None);
    for _ in 0..100 {
        if matches!(evaluate(page, "typeof playRemote === 'function' && !!document.body").await,
            Ok(result) if result.value == Some(Value::Bool(true)))
        {
            return;
        }
        sleep(Duration::from_millis(25)).await;
    }
    panic!("fixture document did not load");
}

async fn check(page: &Page, expression: &str) {
    let mut request = EvaluateParams::new(expression);
    request.await_promise = Some(true);
    let reply = page.execute(request).await.unwrap().result;
    assert!(
        reply.exception_details.is_none(),
        "fixture JS failed at {expression}"
    );
    assert_eq!(reply.result.value, Some(Value::Bool(true)), "{expression}");
}

async fn run_fixture(browser: &Browser) {
    let other = fixture_tab(browser).await;
    navigate(&other, &format!("{ORIGIN}/other")).await;
    check(&other, "playRemote(997, 0.35)").await;

    for cached_peer in [false, true] {
        let page = fixture_tab(browser).await;
        let url = format!("{ORIGIN}/room");
        if cached_peer {
            // Register first to construct the receiver through the native alias
            // before the account preload runs. Only its negotiation is hooked.
            page.execute(AddScriptToEvaluateOnNewDocumentParams::new(
                "window.fixtureCachedReceiver = new webkitRTCPeerConnection()",
            ))
            .await
            .unwrap();
        }
        let mut audio = AccountAudio::install_before_navigation(&page, &url)
            .await
            .unwrap();
        navigate(&page, &url).await;
        check(&page, "hookAtFirstScript").await;
        if cached_peer {
            check(&page, "fixtureCachedReceiver === receive").await;
        }
        check(&page, "typeof prefixed === 'function'").await;
        check(&page, "playRemote(440, 0)").await;
        audio.start(&url, 24_000 * 8).await.unwrap();

        // Playback can report success before the worklet receives any input.
        // Measure 380 ms on the sample clock, with a bound on startup time.
        const SILENT_SAMPLES: u64 = 9_120;
        let silent_by = Instant::now() + Duration::from_secs(4);
        let mut missing_samples = 0;
        while missing_samples < SILENT_SAMPLES && Instant::now() < silent_by {
            let batch = audio.read().await.unwrap();
            assert!(batch.frames.is_empty(), "silence promoted to ready PCM");
            for gap in batch.missing {
                let samples = gap.samples();
                assert_eq!(
                    samples.start, missing_samples,
                    "silence gap was discontinuous"
                );
                missing_samples = samples.end;
            }
            sleep(Duration::from_millis(20)).await;
        }
        assert!(
            missing_samples >= SILENT_SAMPLES,
            "silent input reported {missing_samples} of {SILENT_SAMPLES} samples (cached peer: {cached_peer})"
        );
        check(&other, "isReceiving()").await;
        check(
            &other,
            "typeof window.__callperchAccountAudio === 'undefined'",
        )
        .await;
        check(&page, "(level.gain.value = 0.14) > 0").await;

        let mut pcm = Vec::new();
        let by = Instant::now() + Duration::from_secs(4);
        while pcm.len() < 12_000 && Instant::now() < by {
            for frame in audio.read().await.unwrap().frames {
                let interval = frame.interval.samples();
                let (samples, remainder) = frame.pcm16_le.as_chunks::<2>();
                assert!(remainder.is_empty());
                pcm.extend(
                    interval.zip(
                        samples
                            .iter()
                            .map(|&bytes| f64::from(i16::from_le_bytes(bytes)) / 32768.0),
                    ),
                );
            }
            sleep(Duration::from_millis(20)).await;
        }
        assert!(
            pcm.len() >= 12_000,
            "too little remote PCM, got {}",
            pcm.len()
        );
        let expected = tone(&pcm, 440.0);
        let unrelated = tone(&pcm, 997.0);
        eprintln!("cached_peer={cached_peer} 440Hz={expected:.4} 997Hz={unrelated:.4}");
        assert!(expected > 0.018, "expected the capture-tab tone");
        assert!(unrelated < expected / 10.0, "captured the other tab's tone");
        check(&page, "isReceiving()").await;
        check(&other, "isReceiving()").await;

        check(&page, "history.pushState({}, '', '/room?changed=1'); true").await;
        assert!(audio.read().await.is_err(), "capture survived navigation");
        page.close().await.unwrap();
        check(&other, "isReceiving()").await;
    }
    other.close().await.unwrap();
}

fn tone(pcm: &[(u64, f64)], hz: f64) -> f64 {
    let (mut real, mut imaginary) = (0.0, 0.0);
    for &(offset, sample) in pcm {
        let (sin, cos) = (TAU * hz * offset as f64 / 24_000.0).sin_cos();
        real += sample * cos;
        imaginary += sample * sin;
    }
    2.0 * real.hypot(imaginary) / pcm.len() as f64
}
