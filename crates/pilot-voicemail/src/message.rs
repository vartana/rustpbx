use crate::silence::{Activity, TRAILING};
use anyhow::Result;
use async_trait::async_trait;
use rustpbx::call::app::{
    AppAction, ApplicationContext, CallApp, CallAppType, CallController, RecordingInfo,
};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use uuid::Uuid;

use crate::store::{Mailbox, Store};

const SILENCE_TIMER: &str = "voicemail-silence";

pub struct MessageApp {
    store: Arc<Store>,
    mailbox: Mailbox,
    greeting: String,
    recording: Option<Uuid>,
    activity: Arc<Mutex<Activity>>,
    lead_in_track: Option<String>,
    greeting_track: Option<String>,
}

impl MessageApp {
    pub fn new(store: Arc<Store>, mailbox: Mailbox, greeting: String) -> Self {
        Self {
            store,
            mailbox,
            greeting,
            recording: None,
            activity: Default::default(),
            lead_in_track: None,
            greeting_track: None,
        }
    }

    async fn finish(
        &mut self,
        recording: &RecordingInfo,
        context: &ApplicationContext,
    ) -> Result<AppAction> {
        if let Some(id) = self.recording.take() {
            let expected = self.store.pending(self.mailbox, id);
            if expected == std::path::Path::new(&recording.path) {
                if !self.activity.lock().unwrap().heard() {
                    match tokio::fs::remove_file(&expected).await {
                        Ok(()) => (),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                        Err(e) => tracing::warn!(%e, "Could not remove silent voicemail"),
                    }
                    return Ok(AppAction::Hangup {
                        reason: None,
                        code: None,
                    });
                }
                let call = &context.call_info;
                let private = call.sip_headers.iter().any(|(name, value)| {
                    name.eq_ignore_ascii_case("privacy")
                        && value.split(';').any(|part| {
                            ["id", "user", "header"]
                                .iter()
                                .any(|token| part.trim().eq_ignore_ascii_case(token))
                        })
                });
                let caller = (!private)
                    .then(|| rustpbx::models::call_record::extract_sip_username(&call.caller))
                    .flatten()
                    .filter(|value| {
                        let number = value.strip_prefix('+').unwrap_or(value);
                        (1..=15).contains(&number.len())
                            && number.bytes().all(|digit| digit.is_ascii_digit())
                    });
                self.store
                    .publish(self.mailbox, id, caller, recording.duration.as_secs_f64())
                    .await?;
                return Ok(AppAction::Hangup {
                    reason: None,
                    code: None,
                });
            }
            self.recording = Some(id);
        }
        Ok(AppAction::Continue)
    }
}

#[async_trait]
impl CallApp for MessageApp {
    fn app_type(&self) -> CallAppType {
        CallAppType::Voicemail
    }
    fn name(&self) -> &str {
        "pilot_voicemail"
    }

    async fn on_enter(
        &mut self,
        controller: &mut CallController,
        _: &ApplicationContext,
    ) -> Result<AppAction> {
        if !self.store.settings(self.mailbox).await.enabled {
            return Ok(AppAction::Hangup {
                reason: None,
                code: Some(480),
            });
        }
        controller.answer().await?;
        let lead_in = controller
            .play_audio(self.store.lead_in().to_string_lossy(), false)
            .await?;
        self.lead_in_track = Some(lead_in.track_id().to_owned());
        Ok(AppAction::Continue)
    }

    async fn on_audio_complete(
        &mut self,
        track: String,
        controller: &mut CallController,
        context: &ApplicationContext,
    ) -> Result<AppAction> {
        if self.lead_in_track.as_deref() == Some(track.as_str()) {
            self.lead_in_track = None;
            let custom = self.store.greeting(self.mailbox);
            let greeting = if self.store.has_greeting(self.mailbox).await {
                custom.to_string_lossy().into_owned()
            } else {
                self.greeting.clone()
            };
            let track = controller.play_audio(&greeting, false).await?;
            self.greeting_track = Some(track.track_id().to_owned());
        } else if self.greeting_track.as_deref() == Some(track.as_str()) {
            self.greeting_track = None;
            let id = Uuid::new_v4();
            let path = self.store.pending(self.mailbox, id);
            self.activity.lock().unwrap().start(Instant::now());
            context
                .session_extensions
                .write()
                .insert(Activity::observer(
                    &self.activity,
                    path.to_string_lossy().into_owned(),
                ));
            controller
                .start_recording_mono(
                    path.to_string_lossy(),
                    Some(Duration::from_secs(120)),
                    false,
                )
                .await?;
            self.recording = Some(id);
            controller.set_timeout(SILENCE_TIMER, TRAILING);
        }
        Ok(AppAction::Continue)
    }

    async fn on_timeout(
        &mut self,
        timeout_id: String,
        controller: &mut CallController,
        context: &ApplicationContext,
    ) -> Result<AppAction> {
        if timeout_id != SILENCE_TIMER || self.recording.is_none() {
            return Ok(AppAction::Continue);
        }
        let remaining = self.activity.lock().unwrap().remaining(Instant::now());
        if !remaining.is_zero() {
            controller.set_timeout(SILENCE_TIMER, remaining);
            return Ok(AppAction::Continue);
        }
        tracing::info!("Voicemail silence timeout");
        match tokio::time::timeout(Duration::from_secs(3), controller.stop_recording()).await {
            Ok(Ok(recording)) => self.finish(&recording, context).await,
            _ => {
                tracing::warn!("Voicemail recorder did not confirm stop");
                Ok(AppAction::Hangup {
                    reason: None,
                    code: None,
                })
            }
        }
    }

    async fn on_dtmf(
        &mut self,
        digit: String,
        controller: &mut CallController,
        context: &ApplicationContext,
    ) -> Result<AppAction> {
        if digit == "#" && self.recording.is_some() {
            let recording = controller.stop_recording().await?;
            return self.finish(&recording, context).await;
        }
        Ok(AppAction::Continue)
    }

    async fn on_record_complete(
        &mut self,
        recording: RecordingInfo,
        _: &mut CallController,
        context: &ApplicationContext,
    ) -> Result<AppAction> {
        self.finish(&recording, context).await
    }
}
