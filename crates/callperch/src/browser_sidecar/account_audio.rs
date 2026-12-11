//! PCM from observed remote audio tracks in one capture-owned top document.

use chromiumoxide::{
    Page,
    cdp::{
        browser_protocol::page::{
            AddScriptToEvaluateOnNewDocumentParams, EnableParams as EnablePage,
            RemoveScriptToEvaluateOnNewDocumentParams, ScriptIdentifier,
        },
        js_protocol::runtime::{
            EnableParams as EnableRuntime, EvaluateParams, RemoteObject, RemoteObjectType,
        },
    },
};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Value, json};
use url::{Position, Url};

use crate::guest::chromium::{AudioBatch, PageError, audio::Audio, command as audio_command};

const SCRIPT: &str = include_str!("../guest/chromium/audio.js");
const WORKLET: &str = include_str!("../guest/chromium/audio-worklet.js");

pub(super) struct AccountAudio {
    page: Page,
    key: String,
    preload: Option<ScriptIdentifier>,
    audio: Option<Audio>,
}

impl AccountAudio {
    /// Register on the new capture tab before its first provider navigation.
    pub(super) async fn install_before_navigation(
        page: &Page,
        room_url: &str,
    ) -> Result<Self, PageError> {
        let url = Url::parse(room_url).map_err(|_| PageError::AudioUnavailable)?;
        if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
            return Err(PageError::AudioUnavailable);
        }
        let mut bytes = [0; 32];
        SystemRandom::new()
            .fill(&mut bytes)
            .map_err(|_| PageError::AudioUnavailable)?;
        let key = bytes
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();

        // chromiumoxide's target setup enables neither domain. Complete these
        // commands and register the preload before Page.navigate.
        audio_command(page.execute(EnablePage::default())).await?;
        audio_command(page.execute(EnableRuntime::default())).await?;
        let blank = evaluate(page, "location.href === 'about:blank'").await?;
        if blank.value != Some(Value::Bool(true)) {
            return Err(PageError::AudioUnavailable);
        }
        let source = format!(
            "{}({}, {}, {}, null, true);",
            SCRIPT.trim_end(),
            json!(&url[..Position::AfterPath]),
            json!(key),
            json!(WORKLET),
        );
        let preload =
            audio_command(page.execute(AddScriptToEvaluateOnNewDocumentParams::new(source)))
                .await?
                .result
                .identifier;
        Ok(Self {
            page: page.clone(),
            key,
            preload: Some(preload),
            audio: None,
        })
    }

    /// Use the exact top-document href from the verified admission observation.
    pub(super) async fn start(&mut self, admitted_url: &str, limit: u64) -> Result<(), PageError> {
        let preload = self.preload.take().ok_or(PageError::InvalidAudio)?;
        audio_command(
            self.page
                .execute(RemoveScriptToEvaluateOnNewDocumentParams::new(preload)),
        )
        .await?;
        let expression = format!(
            "location.href === {} ? window.__callperchAccountAudio : undefined",
            json!(admitted_url),
        );
        let control = evaluate(&self.page, expression).await?;
        if control.r#type != RemoteObjectType::Function {
            return Err(PageError::AudioUnavailable);
        }
        let mut audio = Audio::admitted(
            control.object_id.ok_or(PageError::AudioUnavailable)?,
            admitted_url.to_owned(),
        );
        // The object ID belongs to this document. Shared calls cannot resolve
        // a fresh control object after a document replacement.
        audio.start(&self.page, &self.key, limit).await?;
        self.audio = Some(audio);
        Ok(())
    }

    pub(super) async fn read(&mut self) -> Result<AudioBatch, PageError> {
        self.audio
            .as_mut()
            .ok_or(PageError::AudioUnavailable)?
            .read(&self.page, &self.key)
            .await
    }
}

async fn evaluate(page: &Page, expression: impl Into<String>) -> Result<RemoteObject, PageError> {
    let mut request = EvaluateParams::new(expression);
    request.silent = Some(true);
    let response = audio_command(page.execute(request)).await?.result;
    if response.exception_details.is_some() {
        return Err(PageError::AudioUnavailable);
    }
    Ok(response.result)
}

#[cfg(test)]
mod tests;
