use std::sync::Arc;

use chromiumoxide::{
    Page,
    cdp::{
        browser_protocol::{
            input::SetIgnoreInputEventsParams,
            network::LoaderId,
            page::{
                CreateIsolatedWorldParams, EventFrameNavigated, Frame, FrameId, GetFrameTreeParams,
                NavigateParams,
            },
        },
        js_protocol::runtime::{EvaluateParams, EventExecutionContextCreated, ExecutionContextId},
    },
    listeners::EventStream,
};
use futures_util::{FutureExt, Stream, StreamExt};
use serde_json::json;

use crate::{
    guest::{Decision, Failure, chromium::AudioBatch},
    meeting_link::MeetingLink,
};

use super::{account_audio::AccountAudio, account_driver::account_preparation::TeamsPreparation};

const OBSERVER: &str = include_str!("account-observe.js");
const PREPARATION: &str = include_str!("account-preparation.js");
const TEAMS_HOME: &str = "https://teams.live.com/v2/";
const WORLD: &str = "callperch-account";

struct Navigation<Changes = EventStream<EventFrameNavigated>> {
    frame_id: FrameId,
    loader: LoaderId,
    changes: Changes,
    unique_context: Option<String>,
}

impl<Changes> Navigation<Changes>
where
    Changes: Stream<Item = Arc<EventFrameNavigated>> + Unpin,
{
    fn check_frame(&self, frame: &Frame) -> Result<(), Failure> {
        if frame.id == self.frame_id && frame.loader_id == self.loader {
            return Ok(());
        }
        let sign_in = url::Url::parse(&frame.url).is_ok_and(|url| {
            matches!(
                url.origin().ascii_serialization().as_str(),
                "https://accounts.google.com"
                    | "https://login.live.com"
                    | "https://login.microsoftonline.com"
            )
        });
        Err(if sign_in {
            Failure::IdentityRequired
        } else {
            Failure::UnsupportedNavigation
        })
    }

    fn check(&mut self, frame: &Frame) -> Result<(), Failure> {
        self.check_frame(frame)?;
        // A replacement can commit and then leave before the next snapshot.
        while let Some(event) = self.changes.next().now_or_never() {
            let event = event.ok_or(Failure::UnsupportedNavigation)?;
            let committed = &event.frame;
            if committed.parent_id.is_none() {
                self.check_frame(committed)?;
            }
        }
        Ok(())
    }

    async fn bind_context(&mut self, page: &Page) -> Result<(), Failure> {
        let unsupported = Failure::UnsupportedNavigation;
        let mut contexts = page
            .event_listener::<EventExecutionContextCreated>()
            .await
            .map_err(|_| unsupported)?;
        let mut world = CreateIsolatedWorldParams::new(self.frame_id.clone());
        world.world_name = Some(WORLD.into());
        let context = page
            .execute(world)
            .await
            .map_err(|_| unsupported)?
            .result
            .execution_context_id;
        let unique = loop {
            let event = contexts.next().await.ok_or(unsupported)?;
            if let Some(unique) = self.context_identity(&context, &event) {
                break unique.to_owned();
            }
        };
        // Creating a world targets a frame, which survives a same-URL reload.
        // Correlate its context notification to the original top-level loader
        // after creation, before passing any provider action to the renderer.
        let frame = top_frame(page).await.map_err(|_| unsupported)?;
        self.check_frame(&frame)?;
        // Chromiumoxide can resolve GetFrameTree before forwarding queued
        // frame events to the listener. This read-only round trip flushes
        // those events and confirms that the unique context still resolves.
        let probe = page
            .execute(context_evaluation(&unique, "true".into()))
            .await
            .map_err(|_| unsupported)?
            .result;
        if probe.exception_details.is_some() || probe.result.value != Some(true.into()) {
            return Err(unsupported);
        }
        self.accept_context(unique, &frame)
    }

    fn context_identity<'a>(
        &self,
        id: &ExecutionContextId,
        event: &'a EventExecutionContextCreated,
    ) -> Option<&'a str> {
        let context = &event.context;
        let aux = context.aux_data.as_ref()?;
        let frame_id = aux.get("frameId")?.as_str()?;
        (context.id == *id
            && context.name == WORLD
            && frame_id == self.frame_id.as_ref()
            && aux.get("type")?.as_str()? == "isolated"
            && !context.unique_id.is_empty())
        .then_some(context.unique_id.as_str())
    }

    fn accept_context(&mut self, unique: String, frame: &Frame) -> Result<(), Failure> {
        self.check(frame)?;
        self.unique_context = Some(unique);
        Ok(())
    }

    fn action_request(&self, expression: String) -> Option<EvaluateParams> {
        Some(context_evaluation(
            self.unique_context.as_deref()?,
            expression,
        ))
    }
}

fn context_evaluation(unique_context: &str, expression: String) -> EvaluateParams {
    let mut request = EvaluateParams::new(expression);
    // CDP checks this identity even if navigation races the command and the
    // replacement context happens to reuse the numeric context ID.
    request.unique_context_id = Some(unique_context.to_owned());
    request.return_by_value = Some(true);
    request.silent = Some(true);
    request
}

async fn top_frame(page: &Page) -> Result<Frame, ()> {
    Ok(page
        .execute(GetFrameTreeParams::default())
        .await
        .map_err(|_| ())?
        .result
        .frame_tree
        .frame)
}

pub(super) enum AccountRoute {
    Meet(MeetingLink),
    Teams(TeamsPreparation),
}

/// Capture-scoped view of a tab in the already authenticated browser. The
/// owner must close the exact target before reusing the browser capture slot.
pub(super) struct AccountPage {
    page: Page,
    provider: &'static str,
    url: String,
    identity: String,
    preparation: Option<TeamsPreparation>,
    navigation: Option<Navigation>,
    entry_requested: bool,
    audio: Option<AccountAudio>,
}

impl AccountPage {
    pub(super) fn new(page: Page, route: AccountRoute, identity: String) -> Self {
        let (provider, url, preparation) = match route {
            AccountRoute::Meet(link) => ("meet", link.as_str().to_owned(), None),
            AccountRoute::Teams(request) => ("teams", TEAMS_HOME.into(), Some(request)),
        };
        Self {
            page,
            provider,
            url,
            identity,
            preparation,
            navigation: None,
            entry_requested: false,
            audio: None,
        }
    }

    pub(super) async fn observe(&mut self) -> Result<Decision, ()> {
        let Some(navigation) = &mut self.navigation else {
            // This is the fresh capture target. Ignore physical browser input
            // before loading the provider, while permitting isolated DOM actions.
            self.page
                .execute(SetIgnoreInputEventsParams::new(true))
                .await
                .map_err(|_| ())?;
            self.audio = Some(
                AccountAudio::install_before_navigation(&self.page, &self.url)
                    .await
                    .map_err(|_| ())?,
            );
            let changes = self
                .page
                .event_listener::<EventFrameNavigated>()
                .await
                .map_err(|_| ())?;
            let navigation = self
                .page
                .execute(NavigateParams::new(self.url.as_str()))
                .await
                .map_err(|_| ())?
                .result;
            if navigation.error_text.is_some() || navigation.is_download == Some(true) {
                return Ok(Decision::Fail(Failure::UnsupportedNavigation));
            }
            let Some(loader) = navigation.loader_id else {
                return Ok(Decision::Fail(Failure::UnsupportedNavigation));
            };
            self.navigation = Some(Navigation {
                frame_id: navigation.frame_id,
                loader,
                changes,
                unique_context: None,
            });
            return Ok(Decision::Wait);
        };
        let frame = top_frame(&self.page).await?;
        if navigation.unique_context.is_none() && frame.url == "about:blank" {
            return Ok(Decision::Wait);
        }
        if let Err(failure) = navigation.check(&frame) {
            return Ok(Decision::Fail(failure));
        }
        if navigation.unique_context.is_none()
            && let Err(failure) = navigation.bind_context(&self.page).await
        {
            return Ok(Decision::Fail(failure));
        }
        let expression = format!(
            "({OBSERVER})({}, {}, {}, {}, {}, ({PREPARATION}));",
            json!(self.provider),
            json!(self.url),
            json!(self.identity),
            self.entry_requested,
            self.preparation
                .as_ref()
                .map_or(serde_json::Value::Null, |request| {
                    json!({"meetingId": request.meeting_id, "passcode": request.passcode})
                }),
        );
        let request = navigation.action_request(expression).ok_or(())?;
        let result = self.page.execute(request).await.map_err(|_| ())?.result;
        if result.exception_details.is_some() {
            return Err(());
        }
        match result
            .result
            .value
            .as_ref()
            .and_then(|value| value.as_str())
        {
            Some("wait") => Ok(Decision::Wait),
            Some("form_submitted") if self.preparation.take().is_some() => Ok(Decision::Wait),
            Some("prejoin") => Ok(Decision::Prejoin(None)),
            Some("join_requested") if self.preparation.is_none() && !self.entry_requested => {
                self.entry_requested = true;
                Ok(Decision::Prejoin(None))
            }
            Some("lobby") if self.entry_requested => Ok(Decision::Lobby),
            Some("admitted") if self.entry_requested => Ok(Decision::Admitted),
            Some("removed") => Ok(Decision::Removed),
            Some("ended") => Ok(Decision::Ended),
            Some("identity_required") => Ok(Decision::Fail(Failure::IdentityRequired)),
            Some("admission_denied") => Ok(Decision::Fail(Failure::AdmissionDenied)),
            Some("unsupported_navigation" | "room_unverified") => {
                Ok(Decision::Fail(Failure::UnsupportedNavigation))
            }
            _ => Err(()),
        }
    }

    pub(super) async fn start_audio(&mut self, samples: u64) -> Result<(), ()> {
        self.audio
            .as_mut()
            .ok_or(())?
            .start(&self.url, samples)
            .await
            .map_err(|_| ())
    }

    pub(super) async fn read_audio(&mut self) -> Result<AudioBatch, ()> {
        self.audio.as_mut().ok_or(())?.read().await.map_err(|_| ())
    }
}
#[cfg(test)]
mod tests {
    use chromiumoxide::cdp::{
        browser_protocol::page::{
            CrossOriginIsolatedContextType, GatedApiFeatures, NavigationType, SecureContextType,
        },
        js_protocol::runtime::ExecutionContextDescription,
    };
    use futures_util::stream;

    use super::*;

    const URL: &str = "https://meet.example.test/scheduled";
    const FRAME: &str = "capture-frame";
    const LOADER: &str = "original-loader";
    const CLICK: &str = "document.querySelector('button').click()";

    fn frame(loader: &str) -> Frame {
        Frame::builder()
            .id(FrameId::new(FRAME))
            .loader_id(LoaderId::new(loader))
            .url(URL)
            .domain_and_registry("example.test")
            .security_origin("https://meet.example.test")
            .mime_type("text/html")
            .secure_context_type(SecureContextType::Secure)
            .cross_origin_isolated_context_type(CrossOriginIsolatedContextType::NotIsolated)
            .gated_api_features(Vec::<GatedApiFeatures>::new())
            .build()
            .unwrap()
    }

    fn navigation(
        changes: impl IntoIterator<Item = Frame, IntoIter: Unpin>,
    ) -> Navigation<impl Stream<Item = Arc<EventFrameNavigated>> + Unpin> {
        let events = stream::iter(changes.into_iter().map(|frame| {
            Arc::new(EventFrameNavigated {
                frame,
                r#type: NavigationType::Navigation,
            })
        }));
        Navigation {
            frame_id: FrameId::new(FRAME),
            loader: LoaderId::new(LOADER),
            changes: events.chain(stream::pending()),
            unique_context: None,
        }
    }

    fn context(unique_id: &str) -> EventExecutionContextCreated {
        let mut context = ExecutionContextDescription::new(
            ExecutionContextId::new(7),
            "https://meet.example.test",
            WORLD,
            unique_id,
        );
        context.aux_data = Some(json!({"frameId": FRAME, "type": "isolated"}));
        EventExecutionContextCreated { context }
    }

    #[test]
    fn cannot_dispatch_join_when_same_url_reloads_during_world_creation() {
        let mut navigation = navigation([]);
        navigation.check(&frame(LOADER)).unwrap();
        let replacement = context("replacement-context");
        let unique = navigation
            .context_identity(&replacement.context.id, &replacement)
            .unwrap();
        assert_eq!(
            navigation.accept_context(unique.into(), &frame("replacement-loader")),
            Err(Failure::UnsupportedNavigation)
        );
        assert!(navigation.action_request(CLICK.into()).is_none());
    }

    #[test]
    fn cannot_dispatch_join_when_a_replacement_commits_between_matching_snapshots() {
        let mut navigation = navigation([frame("replacement-loader"), frame(LOADER)]);
        assert_eq!(
            navigation.accept_context("replacement-context".into(), &frame(LOADER)),
            Err(Failure::UnsupportedNavigation)
        );
        assert!(navigation.action_request(CLICK.into()).is_none());
    }

    #[test]
    fn join_command_stays_bound_to_the_original_context_when_numeric_id_is_reused() {
        let mut navigation = navigation([frame(LOADER)]);
        let original = context("original-context");
        let unique = navigation
            .context_identity(&original.context.id, &original)
            .unwrap();
        navigation
            .accept_context(unique.into(), &frame(LOADER))
            .unwrap();
        let request =
            serde_json::to_value(navigation.action_request(CLICK.into()).unwrap()).unwrap();
        let replacement = context("replacement-context");
        assert_eq!(replacement.context.id, original.context.id);
        assert_eq!(request["uniqueContextId"], original.context.unique_id);
        assert_ne!(request["uniqueContextId"], replacement.context.unique_id);
        assert!(request.get("contextId").is_none());
    }
}
