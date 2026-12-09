use std::{
    fs::{self, File},
    io::{self, Read},
    os::unix::fs::MetadataExt,
    path::Path,
    time::{Duration, SystemTime},
};

use capture_core::JoinFailure;
use rustix::fs::{Mode, OFlags, open};
use serde::Deserialize;
use uuid::Uuid;

use crate::{journal::CaptureId, meeting_link::MeetingLink};

const FRESHNESS: Duration = Duration::from_secs(5 * 60);
const MAX_PREPARATION_BYTES: u64 = 8192;

pub(in crate::browser_sidecar) struct TeamsPreparation {
    pub meeting_id: String,
    pub passcode: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    capture_id: String,
    meeting_url: String,
    passcode: String,
}

impl TeamsPreparation {
    pub(super) fn consume(
        directory: &Path,
        capture: CaptureId,
        meeting: &MeetingLink,
    ) -> Result<Self, JoinFailure> {
        let meeting_id = numeric_meeting_id(meeting).ok_or(JoinFailure::PolicyBlocked)?;
        let capture = Uuid::from_bytes(capture.0);
        let path = directory.join(format!("{capture}.teams-join.json"));
        let passcode = consume_request(&path, capture, meeting.as_str(), SystemTime::now)
            .map_err(|_| JoinFailure::IdentityChallenge)?;
        Ok(Self {
            meeting_id: meeting_id.to_owned(),
            passcode,
        })
    }
}

fn numeric_meeting_id(meeting: &MeetingLink) -> Option<&str> {
    meeting
        .as_str()
        .split('?')
        .next()?
        .strip_prefix("https://teams.microsoft.com/meet/")
        .filter(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
}

fn consume_request(
    path: &Path,
    capture: Uuid,
    url: &str,
    now: impl FnOnce() -> SystemTime,
) -> io::Result<String> {
    let file = File::from(open(
        path,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    // The publisher uses an exclusive link, so a second writer can publish
    // only after unlink. Read the exact open inode even if that happens.
    fs::remove_file(path)?;
    let metadata = file.metadata()?;
    let invalid = io::ErrorKind::InvalidData;
    let modified = metadata.modified()?;
    if !metadata.is_file()
        || metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.mode() & 0o7777 != 0o600
        || metadata.len() > MAX_PREPARATION_BYTES
        || now().duration_since(modified).map_err(|_| invalid)? > FRESHNESS
    {
        return Err(invalid.into());
    }
    let mut bytes = Vec::new();
    file.take(MAX_PREPARATION_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_PREPARATION_BYTES {
        return Err(invalid.into());
    }
    let request: Request = serde_json::from_slice(&bytes).map_err(|_| invalid)?;
    if Uuid::try_parse(&request.capture_id).ok() != Some(capture)
        || request.meeting_url != url
        || !(1..=128).contains(&request.passcode.len())
        || !request.passcode.bytes().all(|byte| byte.is_ascii_graphic())
    {
        return Err(invalid.into());
    }
    Ok(request.passcode)
}

#[cfg(test)]
mod tests {
    use std::{
        io::Write,
        os::unix::fs::{OpenOptionsExt, PermissionsExt},
    };

    use super::*;

    const LINK: &str = "https://teams.microsoft.com/meet/1234567890123?p=ignored";

    fn request(path: &Path, capture: Uuid, link: &str) -> SystemTime {
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(path)
            .expect("private fixture file");
        write!(
            file,
            "{}",
            serde_json::json!({"capture_id": capture.to_string(), "meeting_url": link, "passcode": "fixture-pass"})
        )
        .expect("write fixture");
        file.metadata().unwrap().modified().unwrap()
    }

    #[test]
    fn numeric_id_ignores_query_and_thread_links_are_unsupported() {
        assert_eq!(
            numeric_meeting_id(&LINK.parse().unwrap()),
            Some("1234567890123")
        );
        let thread = "https://teams.microsoft.com/l/meetup-join/19%3ameeting_fixture%40thread.v2/0";
        assert_eq!(numeric_meeting_id(&thread.parse().unwrap()), None);
    }

    #[test]
    fn preparation_is_private_exact_fresh_and_single_use() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("fixture.json");
        let capture = Uuid::from_bytes([1; 16]);
        let written = request(&path, capture, LINK);
        assert_eq!(
            consume_request(&path, capture, LINK, || written).unwrap(),
            "fixture-pass"
        );
        assert!(consume_request(&path, capture, LINK, || written).is_err());

        let written = request(&path, capture, LINK);
        assert!(consume_request(&path, Uuid::nil(), LINK, || written).is_err());
        assert!(!path.exists());

        let written = request(&path, capture, LINK);
        assert!(
            consume_request(
                &path,
                capture,
                "https://teams.microsoft.com/meet/999",
                || written
            )
            .is_err()
        );

        let written = request(&path, capture, LINK);
        assert!(
            consume_request(&path, capture, LINK, || written
                + FRESHNESS
                + Duration::from_secs(1))
            .is_err()
        );
        assert!(!path.exists());

        let written = request(&path, capture, LINK);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        assert!(consume_request(&path, capture, LINK, || written).is_err());
        assert!(!path.exists());
    }

    #[test]
    fn reads_only_the_requested_capture_and_uses_the_separate_passcode() {
        let directory = tempfile::tempdir().unwrap();
        let uuid = Uuid::from_bytes([1; 16]);
        let path = directory.path().join(format!("{uuid}.teams-join.json"));
        request(&path, uuid, LINK);
        let meeting = LINK.parse().unwrap();
        assert!(matches!(
            TeamsPreparation::consume(directory.path(), CaptureId([2; 16]), &meeting),
            Err(JoinFailure::IdentityChallenge)
        ));
        assert!(path.exists());
        let prepared =
            TeamsPreparation::consume(directory.path(), CaptureId([1; 16]), &meeting).unwrap();
        assert_eq!(prepared.meeting_id, "1234567890123");
        assert_eq!(prepared.passcode, "fixture-pass");
        assert!(!path.exists());
    }
}
