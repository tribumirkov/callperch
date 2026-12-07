//! Routes used by Teams' browser handoff for numerical meeting links.
//! Intermediate pages carry no actionable evidence. The final guest page
//! must identify the same meeting as the original link.

use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD},
};
use serde::Deserialize;
use url::Url;

use crate::{
    guest::{Failure, MAX_URL_BYTES, validate_navigation},
    meeting_link::{MeetingLink, MeetingProvider},
};

const ORIGIN: &str = "https://teams.microsoft.com";
const LIGHT_PATH: &str = "/light-meetings/launch";
pub(super) const LIGHT_URL: &str = "https://teams.microsoft.com/light-meetings/launch";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Route {
    Original,
    Handoff,
    Light,
}

pub(super) struct Handoff {
    join_path: String,
    passcode: String,
    bound_url: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Coordinates {
    meeting_url: String,
    meeting_code: String,
    passcode: String,
}

impl Handoff {
    pub(super) fn new(meeting: &MeetingLink) -> Option<Self> {
        if meeting.provider() != MeetingProvider::MicrosoftTeams {
            return None;
        }
        let url = Url::parse(meeting.as_str()).ok()?;
        if !url.path().starts_with("/meet/") {
            return None;
        }
        Some(Self {
            join_path: url.path().to_owned(),
            passcode: unique_parameter(&url, "p")?,
            bound_url: None,
        })
    }

    pub(super) fn passcode(&self) -> &str {
        &self.passcode
    }

    fn is_same_invite(&self, url: &Url) -> bool {
        url.path() == self.join_path && parameter_is(url, "p", &self.passcode)
    }

    pub(super) fn route(
        &mut self,
        meeting: &MeetingLink,
        location: &str,
    ) -> Result<Route, Failure> {
        let ordinary = validate_navigation(meeting, location);
        if ordinary == Err(Failure::IdentityRequired) {
            return Err(Failure::IdentityRequired);
        }
        if let Some(bound) = self.bound_url.as_deref() {
            return if location == bound {
                Ok(Route::Light)
            } else {
                Err(Failure::UnsupportedNavigation)
            };
        }
        let url = teams_url(location).ok_or(Failure::UnsupportedNavigation)?;
        match url.path() {
            _ if ordinary.is_ok() && self.is_same_invite(&url) => Ok(Route::Original),
            // Teams uses both relative and absolute launcher URLs. This page
            // can load while the adapter waits. It contributes no controls.
            "/dl/launcher/launcher.html" if url.fragment().is_none() => Ok(Route::Handoff),
            "/v2/" if self.matches_shell(&url) => Ok(Route::Handoff),
            LIGHT_PATH if self.matches_light(&url) => {
                self.bound_url = Some(location.to_owned());
                Ok(Route::Light)
            }
            _ => Err(Failure::UnsupportedNavigation),
        }
    }

    fn matches_shell(&self, url: &Url) -> bool {
        // The empty shell can load before Teams writes the guest fragment.
        if url.fragment().is_none() {
            return url.query().is_none() || url.query() == Some("meetingjoin=true");
        }
        parameter_is(url, "meetingjoin", "true")
            && url
                .fragment()
                .and_then(|fragment| teams_url(&format!("{ORIGIN}{fragment}")))
                .is_some_and(|inner| {
                    self.is_same_invite(&inner) && parameter_is(&inner, "anon", "true")
                })
    }

    fn matches_light(&self, url: &Url) -> bool {
        url.fragment().is_none()
            && parameter_is(url, "anon", "true")
            && parameter_is(url, "p", &self.passcode)
            && unique_parameter(url, "coords")
                .and_then(|encoded| decode_coordinates(&encoded))
                .is_some_and(|coords| {
                    self.join_path.strip_prefix("/meet/") == Some(coords.meeting_code.as_str())
                        && coords.passcode == self.passcode
                        && teams_url(&coords.meeting_url).is_some_and(|invite| {
                            invite.fragment().is_none()
                                && invite.path() == self.join_path
                                && (invite.query().is_none()
                                    || parameter_is(&invite, "p", &self.passcode))
                        })
                })
    }
}

fn decode_coordinates(encoded: &str) -> Option<Coordinates> {
    let bytes = [STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD]
        .iter()
        .find_map(|engine| engine.decode(encoded).ok())?;
    serde_json::from_slice(&bytes).ok()
}

fn teams_url(location: &str) -> Option<Url> {
    if location.len() > MAX_URL_BYTES
        || !location
            .bytes()
            .all(|byte| byte.is_ascii_graphic() && byte != b'\\')
    {
        return None;
    }
    let tail = location.strip_prefix(ORIGIN)?;
    if !tail.starts_with('/') || tail.starts_with("//") {
        return None;
    }
    let url = Url::parse(location).ok()?;
    // Exclude alternate path spellings the URL parser would normalize.
    (url.as_str() == location).then_some(url)
}

fn unique_parameter(url: &Url, key: &str) -> Option<String> {
    let mut values = url
        .query_pairs()
        .filter_map(|(name, value)| (name == key).then_some(value));
    let value = values.next()?;
    (!value.is_empty() && values.next().is_none()).then(|| value.into_owned())
}

fn parameter_is(url: &Url, key: &str, expected: &str) -> bool {
    unique_parameter(url, key).is_some_and(|value| value == expected)
}

#[cfg(test)]
mod tests {
    use super::*;

    const INVITE: &str = "https://teams.microsoft.com/meet/123456?p=ExamplePass";
    const SHELL: &str =
        "https://teams.microsoft.com/v2/?meetingjoin=true#/meet/123456?p=ExamplePass&anon=true";

    fn light(invite: &str, code: &str, passcode: &str) -> String {
        let coords = serde_json::json!({
            "meetingUrl": invite,
            "meetingCode": code,
            "passcode": passcode,
        });
        format!(
            "{LIGHT_URL}?p=ExamplePass&anon=true&coords={}",
            URL_SAFE_NO_PAD.encode(coords.to_string()),
        )
    }

    #[test]
    fn invite_handoff_and_matching_light_page() {
        let meeting = INVITE.parse().unwrap();
        let mut handoff = Handoff::new(&meeting).unwrap();
        let launcher = format!(
            "{ORIGIN}/dl/launcher/launcher.html?url=https%3A%2F%2Fteams.microsoft.com%2Fmeet%2F123456%3Fp%3DExamplePass"
        );
        assert_eq!(handoff.route(&meeting, INVITE), Ok(Route::Original));
        for url in [&launcher, &format!("{ORIGIN}/v2/"), SHELL] {
            assert_eq!(handoff.route(&meeting, url), Ok(Route::Handoff));
        }
        let light = light(INVITE, "123456", "ExamplePass");
        assert_eq!(handoff.route(&meeting, &light), Ok(Route::Light));
        assert_eq!(handoff.route(&meeting, &light), Ok(Route::Light));
        assert_eq!(
            handoff.route(&meeting, &format!("{light}&other=1")),
            Err(Failure::UnsupportedNavigation),
        );
    }

    #[test]
    fn changed_urls_cannot_bind_the_requested_meeting() {
        let meeting = INVITE.parse().unwrap();
        let mut handoff = Handoff::new(&meeting).unwrap();
        let correct = light(INVITE, "123456", "ExamplePass");
        for altered in [
            SHELL.replace("123456", "123457"),
            SHELL.replace("ExamplePass", "DifferentPass"),
            SHELL.replace("teams.microsoft.com", "teams.microsoft.com.example.org"),
            SHELL.replace("anon=true", "anon=true&%61non=false"),
            light(INVITE, "123457", "ExamplePass"),
            light(INVITE, "123456", "DifferentPass"),
            light(
                "https://teams.microsoft.com/meet/123457",
                "123456",
                "ExamplePass",
            ),
            correct.replace("coords=", "other="),
            correct.replace("ExamplePass", "DifferentPass"),
            correct.replace("ExamplePass", "ExamplePass&p=DifferentPass"),
            correct.replace("/light-meetings", "/elsewhere/../light-meetings"),
        ] {
            assert_eq!(
                handoff.route(&meeting, &altered),
                Err(Failure::UnsupportedNavigation)
            );
        }
    }
}
