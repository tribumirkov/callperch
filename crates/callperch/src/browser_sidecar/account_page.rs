use chromiumoxide::{
    Page,
    cdp::{
        browser_protocol::{
            input::SetIgnoreInputEventsParams,
            network::LoaderId,
            page::{CreateIsolatedWorldParams, FrameId, GetFrameTreeParams, NavigateParams},
        },
        js_protocol::runtime::EvaluateParams,
    },
};
use serde_json::json;

use crate::{
    guest::{Decision, Failure, chromium::AudioBatch},
    meeting_link::MeetingLink,
};

use super::{account_audio::AccountAudio, account_driver::account_preparation::TeamsPreparation};

const OBSERVER: &str = include_str!("account-observe.js");
const PREPARATION: &str = include_str!("account-preparation.js");
const TEAMS_HOME: &str = "https://teams.live.com/v2/";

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
    navigation: Option<(FrameId, LoaderId)>,
    committed: bool,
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
            committed: false,
            entry_requested: false,
            audio: None,
        }
    }

    pub(super) async fn observe(&mut self) -> Result<Decision, ()> {
        let Some((frame_id, loader)) = &self.navigation else {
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
            self.navigation = Some((navigation.frame_id, loader));
            return Ok(Decision::Wait);
        };
        let frame = self
            .page
            .execute(GetFrameTreeParams::default())
            .await
            .map_err(|_| ())?
            .result
            .frame_tree
            .frame;
        if !self.committed && frame.url == "about:blank" {
            return Ok(Decision::Wait);
        }
        if frame.id != *frame_id || frame.loader_id != *loader {
            let sign_in = url::Url::parse(&frame.url).is_ok_and(|url| {
                matches!(
                    url.origin().ascii_serialization().as_str(),
                    "https://accounts.google.com"
                        | "https://login.live.com"
                        | "https://login.microsoftonline.com"
                )
            });
            return Ok(Decision::Fail(if sign_in {
                Failure::IdentityRequired
            } else {
                Failure::UnsupportedNavigation
            }));
        }
        self.committed = true;
        let mut world = CreateIsolatedWorldParams::new(frame.id);
        world.world_name = Some("callperch-account".into());
        let context = self
            .page
            .execute(world)
            .await
            .map_err(|_| ())?
            .result
            .execution_context_id;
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
        let mut request = EvaluateParams::new(expression);
        request.context_id = Some(context);
        request.return_by_value = Some(true);
        request.silent = Some(true);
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
            Some("unsupported_navigation") => Ok(Decision::Fail(Failure::UnsupportedNavigation)),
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
